//! Bar modules.
//!
//! One module = one file = one [`ModuleId`]. Every module file exposes the
//! same small surface, and the [`modules!`] macro below wires the registry, so
//! adding a module never touches shared plumbing:
//!
//! ```ignore
//! pub const ISLAND: Island = Island::Start;       // island boundary
//! #[derive(Debug, Clone)] pub enum Event { .. }   // its own messages
//! #[derive(Default)] pub struct State { .. }      // its own state
//! impl State {
//!     /// Push sources. `open` is true while this module's popup is on screen,
//!     /// so detail only worth streaming while it is visible (rates, meters,
//!     /// menu contents) can be subscribed to exactly then. iced starts and
//!     /// stops subscriptions as they appear and disappear from this list.
//!     pub fn subscription(&self, open: bool) -> Subscription<Message>;
//!     pub fn update(&mut self, event: Event) -> Task<Message>;
//!     /// `None` hides the module entirely.
//!     pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>>;
//!     /// Popup content, built only for the popup that is open.
//!     pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>>;
//!     /// Whether `popup` would return `Some` — the bar asks this of every
//!     /// placed module on every frame to know which cells are clickable, so it
//!     /// must be a state test and never build the popup's widgets.
//!     pub fn has_popup(&self) -> bool;
//!     /// True while the module renders something that changes every second.
//!     /// `open` is this module's popup being on screen: a seek bar that only
//!     /// exists in the popup asks for the fast clock only while it is there.
//!     pub fn fast_tick(&self, open: bool) -> bool;
//! }
//! ```
//!
//! Modules never poll a shell script: each reads its source directly (unix
//! socket, D-Bus signal, niri IPC event stream, kernel interface).

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};

use crate::bar::Message;
use crate::config::Config;
use crate::theme::{Island, Palette};
use cosmic::Element;
use cosmic::app::Task;
use cosmic::iced::Subscription;

/// Config and control name of [`ModuleId::Overflow`].
const OVERFLOW: &str = "overflow";

/// Prefix of a group's config and control name, `group:<name>`.
const GROUP: &str = "group:";

/// Horizontal padding inside an island, in logical pixels.
pub const ISLAND_PADDING: f32 = 10.0;

/// Everything a module needs to render one frame.
pub struct Ctx {
    pub palette: Palette,
    pub height: u32,
    /// Name of the output this frame is being drawn for, when the compositor
    /// has told us; per-output modules (workspaces, taskbar) filter on it.
    pub output: Option<String>,
    /// Wall clock for the frame, so durations agree across modules.
    pub now_ms: i64,
    pub font_size: f32,
    /// Terminal to use for modules that open a TUI.
    pub terminal: crate::programs::Terminal,
    /// The application launcher, when there is one.
    pub launcher: Option<std::sync::Arc<[String]>>,
    /// The launcher cell's glyph, when the config sets one.
    pub launcher_icon: Option<std::sync::Arc<str>>,
    /// strftime format of the `time` cell.
    pub time_format: std::sync::Arc<str>,
    /// Which windows the taskbar strip lists.
    pub taskbar_scope: crate::config::TaskbarScope,
    /// Logical width of the bar this frame is drawn for, once the compositor
    /// has said. A module that can grow without bound needs a budget.
    pub width: Option<f32>,
    /// Physical pixels per logical pixel on this frame's output, for lines
    /// that must be exactly one device pixel wide.
    pub scale: f32,
}

impl Ctx {
    /// Popup type scale. Three steps from the bar's own size, so a card reads
    /// as a hierarchy rather than as one size in several colours: the title of
    /// a popup is as big as the cell it hangs from, a row's own name is a step
    /// down from it, and the detail under that name is a step down again.
    ///
    /// A row's own text: the name of the thing the row is about.
    pub fn body(&self) -> f32 {
        (self.font_size - 2.0).max(10.0)
    }

    /// Secondary text: the detail under a name, a section label, a chip.
    pub fn small(&self) -> f32 {
        (self.font_size - 4.0).max(9.0)
    }
}

/// Shared widget: wheel and right-click over a bar cell.
pub mod pointer;

/// niri's window and workspace tables, shared by `workspaces` and `taskbar`.
pub mod niri;

/// A module drawn by another process. Not in the registry below: extensions are
/// declared in the config, so there are as many of them as the user asked for.
pub mod extension;

/// Modules drawn as one island with one popup. Not in the registry either:
/// groups are declared in the config, like extensions.
pub mod group;

/// Extension and group names come from the config, but a [`ModuleId`] is `Copy` and has
/// to stay meaningful for as long as anything holds one — an open popup, a
/// message already queued, a config reload after that. So each distinct name is
/// registered once in this table and carried as its index. The table only ever
/// grows by names the config actually used.
fn names() -> &'static std::sync::Mutex<Vec<std::sync::Arc<str>>> {
    static NAMES: std::sync::LazyLock<std::sync::Mutex<Vec<std::sync::Arc<str>>>> =
        std::sync::LazyLock::new(Default::default);
    &NAMES
}

/// Index of `name` in the table, registering it on first sight.
fn intern(name: &str) -> u32 {
    let mut names = names().lock().expect("extension name table poisoned");
    if let Some(index) = names.iter().position(|known| &**known == name) {
        return index as u32;
    }
    names.push(std::sync::Arc::from(name));
    (names.len() - 1) as u32
}

/// Index of `name`, and no more: nothing is registered. Names arriving from
/// outside the config — a control command — can only mean something this
/// process already knows, and a table that grew by an entry per typo would
/// never give it back.
fn interned_index(name: &str) -> Option<u32> {
    let names = names().lock().expect("extension name table poisoned");
    names
        .iter()
        .position(|known| &**known == name)
        .map(|index| index as u32)
}

/// The name behind an index. Empty only for an index this process never handed
/// out, which nothing can construct through [`ModuleId`].
fn interned(index: u32) -> std::sync::Arc<str> {
    names()
        .lock()
        .expect("extension name table poisoned")
        .get(index as usize)
        .cloned()
        .unwrap_or_else(|| std::sync::Arc::from(""))
}

macro_rules! modules {
    ($($variant:ident => $module:ident),* $(,)?) => {
        $(pub mod $module;)*

        /// Identifies a module in the config file, on the control socket and
        /// at runtime.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum ModuleId {
            $($variant,)*
            /// A module whose cell and popup come from another process. The
            /// payload identifies its config name; see [`ModuleId::extension`].
            Extension(u32),
            /// The `⋯` cell that holds what a narrow bar folds away. Drawn by
            /// the bar itself, not a module; see [`crate::overflow`].
            Overflow,
            /// Modules drawn as one island with one popup, declared in the
            /// config. The payload identifies its name; see [`ModuleId::group`].
            Group(u32),
        }

        impl ModuleId {
            /// Every built-in module. Extensions are named by the config, so
            /// they are not enumerable here.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// Position of a built-in module in [`ModuleId::ALL`], so a set of
            /// them fits in a bitmask. `None` for an extension: extensions are
            /// named by the config, so there is no fixed set to index into.
            pub fn bit(self) -> Option<u32> {
                match self {
                    Self::Extension(_) | Self::Overflow | Self::Group(_) => None,
                    id => Self::ALL.iter().position(|other| *other == id).map(|at| at as u32),
                }
            }

            /// The name used in config files and control commands. Borrowed for
            /// every built-in module; an extension's name lives in the name
            /// table, so reading it back copies the string.
            pub fn name(self) -> std::borrow::Cow<'static, str> {
                match self {
                    $(Self::$variant => std::borrow::Cow::Borrowed(stringify!($module)),)*
                    Self::Extension(index) => {
                        std::borrow::Cow::Owned(format!("extension:{}", interned(index)))
                    }
                    Self::Overflow => std::borrow::Cow::Borrowed(OVERFLOW),
                    Self::Group(index) => {
                        std::borrow::Cow::Owned(format!("{GROUP}{}", interned(index)))
                    }
                }
            }

            /// The id of the group declared as `[groups.<name>]`.
            pub fn group(name: &str) -> Self {
                Self::Group(intern(name))
            }

            /// The id of the extension declared under `name` in the config.
            pub fn extension(name: &str) -> Self {
                Self::Extension(intern(name))
            }

            pub fn parse(name: &str) -> Option<Self> {
                if let Some(rest) = name.strip_prefix("extension:") {
                    // An undeclared extension is not an error here: placements
                    // are resolved against the declared extensions, and one
                    // with no entry simply draws nothing.
                    return (!rest.is_empty()).then(|| Self::extension(rest));
                }
                if let Some(rest) = name.strip_prefix(GROUP) {
                    return (!rest.is_empty()).then(|| Self::group(rest));
                }
                if name == OVERFLOW {
                    return Some(Self::Overflow);
                }
                Self::ALL.iter().copied().find(|id| id.name() == name)
            }

            /// Like [`ModuleId::parse`], but for a name from outside the config
            /// file: an extension nothing has declared is unknown rather than
            /// newly registered, so a stream of junk on the control socket
            /// cannot grow the name table.
            pub fn parse_declared(name: &str) -> Option<Self> {
                if let Some(rest) = name.strip_prefix("extension:") {
                    return interned_index(rest).map(Self::Extension);
                }
                if let Some(rest) = name.strip_prefix(GROUP) {
                    return interned_index(rest).map(Self::Group);
                }
                if name == OVERFLOW {
                    return Some(Self::Overflow);
                }
                Self::ALL.iter().copied().find(|id| id.name() == name)
            }

            /// Island background role, mirroring the waybar colour chain.
            pub fn island(self) -> Island {
                match self {
                    $(Self::$variant => $module::ISLAND,)*
                    Self::Extension(_) => extension::ISLAND,
                    Self::Overflow | Self::Group(_) => Island::Start,
                }
            }
        }

        /// One variant per module, so module files never edit shared enums.
        #[derive(Debug, Clone)]
        pub enum ModuleEvent {
            $($variant($module::Event),)*
            /// From the extension registered under this name index.
            Extension(u32, extension::Event),
            /// From niri's event stream, which `workspaces` and `taskbar` share.
            Niri(niri::Event),
            /// For the groups' shared popup state: the process table, mlq.
            Group(group::Event),
        }

        impl ModuleEvent {
            /// Which module an event came from, without formatting its payload:
            /// a module event can carry a whole queue snapshot.
            pub fn label(&self) -> Cow<'static, str> {
                match self {
                    $(Self::$variant(_) => Cow::Borrowed(stringify!($module)),)*
                    Self::Extension(index, _) => ModuleId::Extension(*index).name(),
                    Self::Niri(_) => Cow::Borrowed("niri"),
                    Self::Group(_) => Cow::Borrowed("group"),
                }
            }

            /// The one module whose state the event changes, if there is one:
            /// niri's stream feeds both `workspaces` and `taskbar`.
            pub fn module(&self) -> Option<ModuleId> {
                match self {
                    $(Self::$variant(_) => Some(ModuleId::$variant),)*
                    Self::Extension(index, _) => Some(ModuleId::Extension(*index)),
                    Self::Niri(_) => None,
                    // The process table and mlq's queue are shared by the
                    // charted tabs of any group.
                    Self::Group(_) => None,
                }
            }
        }

        /// All module state, owned by the bar.
        #[derive(Default)]
        pub struct Modules {
            $(pub $module: $module::State,)*
            /// One entry per placed extension, keyed by its name index. Built
            /// from the config by [`Modules::sync_extensions`].
            pub extensions: BTreeMap<u32, extension::State>,
            /// The declared groups, and what their popups share.
            pub group: group::State,
            /// The popup on screen as of the last `set_popup`, so a close is
            /// seen once, as a transition, rather than on every update.
            open: Option<Open>,
        }

        impl Modules {
            /// Push subscriptions for the modules that are actually placed.
            /// `popup` is the popup that is open, so a module can stream extra
            /// detail only while it is on screen; see [`Modules::shows`].
            pub fn subscriptions(
                &self,
                config: &Config,
                popup: Option<Open>,
            ) -> Vec<Subscription<Message>> {
                let mut subscriptions = Vec::new();
                $(if config.wants(ModuleId::$variant) {
                    subscriptions
                        .push(self.$module.subscription(self.shows(popup, ModuleId::$variant)));
                })*
                // An extension is a push source whose popup state travels as a
                // command, so it needs no `open` here: see `set_popup`.
                subscriptions.extend(self.extensions.values().map(extension::State::subscription));
                subscriptions.push(self.group.subscription(popup));
                subscriptions
            }

            /// Bring the extension states in line with the config: one running
            /// program per declared extension that some region actually places.
            /// Dropping a state ends its subscription, which kills its process.
            pub fn sync_extensions(&mut self, config: &Config) {
                self.extensions.retain(|index, _| {
                    let id = ModuleId::Extension(*index);
                    // An entry whose command was blanked is a stopped extension,
                    // not a running one with nothing to run: the process has to
                    // go the same way a deleted entry's does.
                    config.wants(id)
                        && config
                            .extension(id)
                            .is_some_and(|entry| !entry.command.is_empty())
                });
                let mut placed = std::collections::BTreeSet::new();
                for entry in &config.extensions {
                    let ModuleId::Extension(index) = ModuleId::extension(&entry.name) else {
                        continue;
                    };
                    if !config.wants(ModuleId::Extension(index)) {
                        continue;
                    }
                    // One name is one module, so a second entry under it is a
                    // typo rather than a second program. `Config::extension`
                    // answers with the first declaration, and this has to agree
                    // even when that first declaration is the blank one — a
                    // duplicate that took over would leave the running process
                    // attached to a state the bar had already dropped.
                    if !placed.insert(index) {
                        log::warn!(
                            "extension `{}` is declared twice; ignoring the later entry",
                            entry.name
                        );
                        continue;
                    }
                    if entry.command.is_empty() {
                        log::warn!("extension `{}` has an empty command", entry.name);
                        continue;
                    }
                    let command: std::sync::Arc<[String]> = entry.command.as_slice().into();
                    match self.extensions.get_mut(&index) {
                        Some(state) => state.set_command(command),
                        None => {
                            self.extensions
                                .insert(index, extension::State::new(index, command));
                        }
                    }
                }
            }

            /// Tell each extension whether its popup is the one on screen, so a
            /// program only gathers popup detail while it can be seen. Returns
            /// the work opening or dismissing a popup starts, such as the scan
            /// the bluetooth popup runs while it is on screen, and ending it.
            pub fn set_popup(&mut self, open: Option<Open>) -> Task<Message> {
                // Popup dismissal can originate at the compositor, output
                // removal or another module. Transient gestures, destructive
                // confirmations and settled row outcomes belong to the
                // visible popup, not the next one. A group's popup shows
                // several modules, and moving between its members hides one
                // and shows another without the popup closing.
                let before = self.open;
                let mut dismissed = Vec::new();
                if before != open {
                    let gone: Vec<ModuleId> = self
                        .candidates(before)
                        .filter(|&id| self.shows(before, id) && !self.shows(open, id))
                        .collect();
                    let new: Vec<ModuleId> = self
                        .candidates(open)
                        .filter(|&id| self.shows(open, id) && !self.shows(before, id))
                        .collect();
                    dismissed = gone.into_iter().map(|id| self.dismissed(id)).collect();
                    dismissed.extend(new.into_iter().map(|id| self.opened(id)));
                    let table = self.group.table(open);
                    self.cpu.set_table(table);
                    self.memory.set_table(table);
                    self.gpu.set_table(table);
                    self.group.set_table(table);
                }
                self.open = open;
                // App icons are drawn by the mixer alone, and looked up for
                // it alone: the volume's own popup, or its tab. The control
                // center's sound menu lists devices, not what is playing.
                let mixer = open.is_some_and(|open| {
                    open.id == ModuleId::Volume
                        || (open.expanded == Some(ModuleId::Volume)
                            && self.group.layout(open.id)
                                == Some(crate::config::GroupLayout::Tabs))
                });
                dismissed.push(self.volume.set_open(mixer));
                let group = &self.group;
                for (index, state) in &mut self.extensions {
                    state.set_open(
                        open.is_some_and(|open| group.shows(open, ModuleId::Extension(*index))),
                    );
                }
                Task::batch(dismissed)
            }

            pub fn update(&mut self, event: ModuleEvent) -> Task<Message> {
                match event {
                    $(ModuleEvent::$variant(event) => self.$module.update(event),)*
                    // An event from an extension the config just dropped has
                    // nowhere to go, and nothing to change.
                    ModuleEvent::Extension(index, event) => match self.extensions.get_mut(&index) {
                        Some(state) => state.update(event),
                        None => Task::none(),
                    },
                    ModuleEvent::Niri(event) => {
                        self.niri(&event);
                        Task::none()
                    }
                    ModuleEvent::Group(event) => self.group.update(event),
                }
            }

            /// The widget shown in the bar, without island styling.
            pub fn view(&self, id: ModuleId, ctx: &Ctx) -> Option<Element<'_, Message>> {
                match id {
                    $(ModuleId::$variant => self.$module.view(ctx),)*
                    ModuleId::Extension(index) => {
                        self.extensions.get(&index)?.view(ctx)
                    }
                    // The bar draws a group's island from its members' cells,
                    // and a quick group's closes on the control center's.
                    ModuleId::Group(_) => (self.group.layout(id)
                        == Some(crate::config::GroupLayout::Quick)
                        && self.has_popup(id))
                    .then(|| group::cell(ctx)),
                    ModuleId::Overflow => None,
                }
            }

            /// Popup content. Only ever called for the popup that is open: the
            /// clickability of a cell comes from `has_popup`, so a closed
            /// popup's rows, icons and D-Bus-fed lists are never built.
            pub fn popup(&self, id: ModuleId, ctx: &Ctx) -> Option<Element<'_, Message>> {
                match id {
                    $(ModuleId::$variant => self.$module.popup(ctx),)*
                    ModuleId::Extension(index) => self.extensions.get(&index)?.popup(ctx),
                    ModuleId::Overflow => None,
                    ModuleId::Group(_) => {
                        let expanded = self.open.filter(|open| open.id == id)?.expanded;
                        group::popup(self, id, expanded, ctx)
                    }
                }
            }

            /// Whether this module would show a popup, without building one.
            pub fn has_popup(&self, id: ModuleId) -> bool {
                match id {
                    $(ModuleId::$variant => self.$module.has_popup(),)*
                    ModuleId::Extension(index) => self
                        .extensions
                        .get(&index)
                        .is_some_and(extension::State::has_popup),
                    ModuleId::Overflow => false,
                    // Quick settings always have something of each member to
                    // show, a tile, a slider or its cell; tabs only the members
                    // with a popup of their own.
                    ModuleId::Group(_) => match self.group.layout(id) {
                        Some(crate::config::GroupLayout::Quick) => {
                            !self.group.members(id).is_empty()
                        }
                        Some(crate::config::GroupLayout::Tabs) => self
                            .group
                            .members(id)
                            .iter()
                            .any(|&member| self.has_popup(member)),
                        None => false,
                    },
                }
            }

            /// True when any placed module renders per-second detail. `popup` is
            /// the popup that is open, if any: per-second detail that only
            /// exists inside a popup does not wake the bar while it is shut.
            pub fn fast_tick(&self, config: &Config, popup: Option<Open>) -> bool {
                $(if config.wants(ModuleId::$variant)
                    && self.$module.fast_tick(self.shows(popup, ModuleId::$variant))
                {
                    return true;
                })*
                false
            }
        }
    };
}

// Registry. One line per module; the file name is the config name.
modules! {
    Time => time,
    Date => date,
    Workspaces => workspaces,
    Taskbar => taskbar,
    Cpu => cpu,
    Memory => memory,
    Gpu => gpu,
    Network => network,
    Bluetooth => bluetooth,
    Volume => volume,
    Mpris => mpris,
    Tray => tray,
    Notifications => notifications,
    Updates => updates,
    Battery => battery,
    Brightness => brightness,
    IdleInhibitor => idle_inhibitor,
    Launcher => launcher,
    Power => power,
}

/// The popup on screen: a module's own, or a group's with one member's part
/// of it expanded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Open {
    pub id: ModuleId,
    /// The member of the group `id` whose part is expanded: the tab shown, or
    /// the section open under the quick settings. `None` outside a group.
    pub expanded: Option<ModuleId>,
}

/// A module's own popup.
impl From<ModuleId> for Open {
    fn from(id: ModuleId) -> Self {
        Self { id, expanded: None }
    }
}

impl Modules {
    /// Whether `id`'s detail is on screen in `open`: its own popup, or a part
    /// of a group's that needs what the module gathers only while it is seen.
    /// Subscriptions and `fast_tick` ask this, so a member of an open group
    /// streams its popup detail exactly when that detail is drawn.
    pub fn shows(&self, open: Option<Open>, id: ModuleId) -> bool {
        open.is_some_and(|open| self.group.shows(open, id))
    }

    /// Every module `open` could show: what [`Self::shows`] is asked about.
    fn candidates(&self, open: Option<Open>) -> impl Iterator<Item = ModuleId> + '_ {
        open.into_iter().flat_map(|open| {
            std::iter::once(open.id).chain(self.group.members(open.id).iter().copied())
        })
    }

    /// The member a group's popup opens on when asked for `expanded`: that
    /// one if it has a part to expand, else none for quick settings and the
    /// first tab that has one for tabs.
    pub fn expanded(&self, group: ModuleId, expanded: Option<ModuleId>) -> Option<ModuleId> {
        self.group
            .expanded(group, expanded, |member| self.has_popup(member))
    }

    /// `id`'s popup just left the screen. Only modules holding state that
    /// belongs to an open popup are told.
    fn dismissed(&mut self, id: ModuleId) -> Task<Message> {
        match id {
            ModuleId::Power => self.power.update(power::Event::Dismiss),
            ModuleId::Mpris => self.mpris.update(mpris::Event::Dismiss),
            ModuleId::Notifications => self.notifications.update(notifications::Event::Closed),
            ModuleId::Network => self.network.update(network::Event::Closed),
            ModuleId::Taskbar => self.taskbar.update(taskbar::Event::Dismissed),
            ModuleId::Workspaces => self.workspaces.update(workspaces::Event::Dismissed),
            // Nothing calendar-related runs while the popup is shut.
            ModuleId::Date => {
                self.date.set_open(false);
                Task::none()
            }
            // A scan started from the popup is the popup's: it must not keep
            // the radio busy, and the bus noisy, once nobody is looking.
            ModuleId::Bluetooth => self.bluetooth.update(bluetooth::Event::Closed),
            ModuleId::Tray => {
                tray::popup_shown(false);
                Task::none()
            }
            _ => Task::none(),
        }
    }

    /// Apply what the config says to the modules that read it outside a frame.
    /// Called at startup and on every reload.
    pub fn configure(&mut self, config: &Config) {
        let workspaces = config.wants(ModuleId::Workspaces);
        let taskbar = config.wants(ModuleId::Taskbar);
        let needs = niri::Needs::of(
            workspaces && config.workspace_windows,
            config.workspace_title,
            taskbar,
        );
        self.workspaces.configure(
            needs,
            workspaces,
            config.workspace_windows,
            config.workspace_title,
        );
        self.taskbar.configure(needs, taskbar);
        self.group.configure(config);
        self.date
            .configure(config.date_format.clone(), &jiff::Zoned::now());
    }

    /// One niri event, for both modules drawn from it. Both keep their own
    /// copy of the tables, so neither depends on the other being placed: the
    /// stream carries no more than the placed ones need, and a few dozen
    /// windows cost nothing to keep twice.
    fn niri(&mut self, event: &niri::Event) {
        self.workspaces.niri(event);
        self.taskbar.niri(event);
    }

    /// `id`'s popup just came on screen. The counterpart of [`Self::dismissed`],
    /// for the modules that need to know someone is looking again, and the
    /// work that looking starts.
    fn opened(&mut self, id: ModuleId) -> Task<Message> {
        match id {
            ModuleId::Network => {
                let _ = self.network.update(network::Event::Opened);
            }
            // The calendar widens its watch to the popup's month grid.
            ModuleId::Date => self.date.set_open(true),
            ModuleId::Tray => tray::popup_shown(true),
            ModuleId::Launcher => self.launcher.opened(),
            // The popup lists what is nearby, which takes a scan to know.
            ModuleId::Bluetooth => return self.bluetooth.update(bluetooth::Event::Opened),
            _ => {}
        }
        Task::none()
    }

    /// Keys `id`'s popup takes for itself while it is open, ahead of the
    /// popup's own keyboard navigation; see [`crate::focus`]. Only modules
    /// that read keys of their own are listed.
    pub fn claims(&self, id: ModuleId) -> crate::focus::Claims {
        match id {
            // Only the expanded part of a group's popup reads keys.
            ModuleId::Group(_) => self
                .open
                .filter(|open| open.id == id)
                .and_then(|open| open.expanded)
                .map(|member| self.claims(member))
                .unwrap_or_default(),
            ModuleId::Power => self.power.claims(),
            ModuleId::Notifications => self.notifications.claims(),
            ModuleId::Brightness => self.brightness.claims(),
            ModuleId::Taskbar => self.taskbar.claims(),
            ModuleId::Workspaces => self.workspaces.claims(),
            ModuleId::Extension(index) => self
                .extensions
                .get(&index)
                .map(extension::State::claims)
                .unwrap_or_default(),
            _ => crate::focus::Claims::default(),
        }
    }

    /// A key for `id`'s open popup, offered to its module first when the
    /// module claims [`crate::focus::Claims::text`].
    pub fn key(
        &mut self,
        id: ModuleId,
        key: &cosmic::iced::keyboard::Key,
        modifiers: cosmic::iced::keyboard::Modifiers,
        text: Option<&str>,
    ) -> crate::focus::Keyed {
        match id {
            ModuleId::Group(_) => match self.open.filter(|open| open.id == id) {
                Some(Open {
                    expanded: Some(member),
                    ..
                }) => self.key(member, key, modifiers, text),
                _ => crate::focus::Keyed::Pass,
            },
            ModuleId::Taskbar => self.taskbar.key(key, modifiers, text),
            ModuleId::Workspaces => self.workspaces.key(key, modifiers, text),
            _ => crate::focus::Keyed::Pass,
        }
    }

    /// Right-click actions. Cross-module policy, so it lives with the registry
    /// rather than in nineteen module files: a right-click does the module's one
    /// obvious verb without opening anything, mirroring the `on-click-right`
    /// bindings of the waybar config this replaces. Anything not listed falls
    /// through to the bar's default, which is to open the module's popup.
    pub fn right_click(&self, id: ModuleId) -> Option<Message> {
        // An extension names its own verb in its frame, or has none.
        if let ModuleId::Extension(index) = id {
            return self.extensions.get(&index)?.right_click();
        }
        let event = match id {
            // Pausing is the verb you want without looking, and the popup's own
            // controls stay for everything else.
            ModuleId::Mpris => ModuleEvent::Mpris(mpris::Event::Dispatch(mpris::Action::PlayPause)),
            // waybar: `volume.sh output mute`.
            ModuleId::Volume => ModuleEvent::Volume(volume::Event::MuteDefault),
            // waybar: `nmcli radio wifi off`, made reversible.
            ModuleId::Network => ModuleEvent::Network(network::Event::ToggleWireless),
            // waybar: `bluetoothctl power off`, made reversible.
            ModuleId::Bluetooth => ModuleEvent::Bluetooth(bluetooth::Event::TogglePowered),
            // waybar: `mako.sh dismiss`.
            ModuleId::Notifications => ModuleEvent::Notifications(notifications::Event::DismissAll),
            // waybar: `pkill -RTMIN+1 waybar`, which is how its update module was
            // told to re-check.
            ModuleId::Updates => ModuleEvent::Updates(updates::Event::CheckNow),
            // Holding the machine awake is a switch, not a menu.
            ModuleId::IdleInhibitor => ModuleEvent::IdleInhibitor(idle_inhibitor::Event::Toggle),
            // Day to night and back. Until a mode exists there is nothing to step
            // through, and the popup is where one is made.
            ModuleId::Brightness if self.brightness.has_modes() => {
                ModuleEvent::Brightness(brightness::Event::CycleMode)
            }
            _ => return None,
        };
        Some(Message::Module(event))
    }
}

impl<'de> Deserialize<'de> for ModuleId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::parse(&name).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown module `{name}`; known modules: extension:<name>, group:<name>, {}",
                Self::ALL
                    .iter()
                    .map(|id| id.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
    }
}
