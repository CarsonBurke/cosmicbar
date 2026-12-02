//! Declarative bar configuration: `$XDG_CONFIG_HOME/cosmicbar/config.toml`.
//!
//! A malformed or missing config never prevents the bar from coming up; the
//! defaults below are the shipped layout.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cosmic::iced::futures::{SinkExt, StreamExt};
use inotify::{EventOwned, EventStream, Inotify, WatchMask};
use serde::Deserialize;

use crate::modules::ModuleId;
use crate::programs::{CommandLine, Terminal};

/// What a save looks like, however the editor performs it: `CLOSE_WRITE` for a
/// write in place, `MOVED_TO` for the write-a-temporary-and-rename every careful
/// editor does, and the two removals so deleting the config falls back to the
/// shipped defaults. `MODIFY` is deliberately absent: it fires while the writer
/// is still going, and half a TOML file is a parse error, not a config.
const FILE_EVENTS: WatchMask = WatchMask::CLOSE_WRITE
    .union(WatchMask::MOVED_TO)
    .union(WatchMask::MOVED_FROM)
    .union(WatchMask::DELETE);
/// The config's own directory coming or going. Removing it takes the config with
/// it, which is a fall back to the defaults, and the same event re-arms the
/// directory watch when it returns.
const DIR_EVENTS: WatchMask = WatchMask::CREATE
    .union(WatchMask::MOVED_TO)
    .union(WatchMask::MOVED_FROM)
    .union(WatchMask::DELETE);
/// One save is a burst of events; this collapses it into a single reload.
const COALESCE: Duration = Duration::from_millis(150);
/// Interval for the fallback watcher, and the fallback watcher only.
const POLL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Bar height in logical pixels; also the exclusive zone.
    pub height: u32,
    /// Base text size in logical pixels.
    pub font_size: f32,
    /// Use bold weight for system text and Nerd Font icons.
    pub font_weight_bold: bool,
    /// Text font family. Unset, the COSMIC interface font, which outside a
    /// COSMIC session is libcosmic's default.
    pub font: Option<String>,
    /// Icon font family. A Nerd Font *Mono* variant: the bar lays glyphs out
    /// as one cell each, and only the Mono variants squeeze every icon into
    /// its cell.
    pub icon_font: String,
    /// Palette name: `system`, `catppuccin-mocha`, or `catppuccin-latte`.
    pub palette: String,
    /// Terminal for the modules that open a TUI, as the file sets it: a known
    /// terminal's name, or the command-line prefix that runs a program in it.
    /// Resolved into [`Config::terminal`] by [`Config::indexed`].
    #[serde(rename = "terminal")]
    terminal_asked: Option<CommandLine>,
    /// The terminal, resolved: the file's, else `$TERMINAL`, else the first
    /// known one installed.
    #[serde(skip)]
    pub terminal: Terminal,
    /// The launcher card's first entry, as the file sets it; `[]` leaves it
    /// out. Resolved into [`Config::launcher`].
    #[serde(rename = "launcher")]
    launcher_asked: Option<CommandLine>,
    /// The application launcher, resolved: the file's, else the first known
    /// one installed.
    #[serde(skip)]
    pub launcher: Option<Arc<[String]>>,
    /// Glyph on the launcher cell. Unset, the distribution's logo.
    pub launcher_icon: Option<Arc<str>>,
    /// The `time` cell, as a strftime format. A format with seconds in it
    /// ticks the bar every second instead of every minute.
    pub time_format: Arc<str>,
    /// The `date` cell, as a strftime format.
    pub date_format: Arc<str>,
    /// Put the bar on the overlay layer instead of top (top is normal).
    pub overlay_layer: bool,
    /// Outputs to place a bar on; empty means every output.
    pub outputs: Vec<String>,
    /// Which windows the taskbar strip lists: `output` for every window on
    /// this bar's display, workspace by workspace, or `workspace` for only
    /// the windows of the workspace that display is showing right now.
    pub taskbar_scope: TaskbarScope,
    /// Draw each workspace as a capsule holding its windows' icons, in column
    /// order, instead of a dot. The separate `taskbar` module keeps working,
    /// for a layout that places it instead. Resolved from
    /// [`Config::windows_asked`] by [`Config::indexed`].
    #[serde(skip)]
    pub workspace_windows: bool,
    /// `workspace_windows` as the file sets it. Left unset, it is on unless a
    /// region places the `taskbar`: the strip holds each workspace's windows,
    /// and beside a taskbar every window would show twice.
    #[serde(rename = "workspace_windows")]
    windows_asked: Option<bool>,
    /// With `workspace_windows`, show the title of the window each output is
    /// showing next to its strip, on outputs wide enough to spare the room.
    pub workspace_title: bool,
    /// Removed: the next-event chip beside the clock, which said less than
    /// the calendar popup's agenda. Accepted and ignored, with a warning from
    /// [`Config::load`], so a config written for it still loads instead of
    /// falling back to the defaults wholesale.
    #[serde(rename = "next_event")]
    removed_next_event: Option<serde::de::IgnoredAny>,
    pub left: Vec<ModuleId>,
    pub center: Vec<ModuleId>,
    pub right: Vec<ModuleId>,
    /// Modules drawn by other processes. A region places one by name, as
    /// `extension:<name>`; see `docs/extensions.md`.
    pub extensions: Vec<Extension>,
    /// Fold order on a bar too narrow for every cell, keyed by placement name:
    /// lower folds into the `⋯` cell first. A module not named here keeps its
    /// default; see [`crate::overflow::default_priority`].
    pub overflow_priority: HashMap<ModuleId, u8>,
    /// Modules drawn as one island with one popup. A region places one by
    /// name, as `group:<name>`; see [`Group`]. The shipped `system` and
    /// `status` groups ([`default_groups`]) are always declared: a
    /// `[groups.<name>]` of the same name replaces one, and any other name is
    /// added beside them.
    pub groups: BTreeMap<String, Group>,
    /// Every declared group with its members resolved, in name order. Derived
    /// from `groups` with the placed mask, for the same reason.
    #[serde(skip)]
    resolved: Vec<Resolved>,
    /// Which built-in modules the three regions place, one bit per
    /// [`ModuleId::bit`]. Derived, never read from the file: iced recomputes
    /// every subscription after every message the bar handles, and answering
    /// [`Config::wants`] for each of nineteen modules — twice over, once for
    /// the subscription list and once for the fast clock — by scanning three
    /// placement lists is a few hundred comparisons per frame to learn
    /// something that only changes when the file does.
    #[serde(skip)]
    placed: u64,
}

/// One `[[extensions]]` entry: a program the bar keeps running, which draws its
/// own cell and popup over stdio.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extension {
    /// Referred to in a region as `extension:<name>`.
    pub name: String,
    /// Program and arguments. The program is spawned once and left running; it
    /// is restarted, with backoff, if it exits.
    pub command: Vec<String>,
}

/// One `[groups.<name>]` entry: modules that share an island and a popup.
///
/// Each member keeps its own cell, wheel and right-click. What a left click
/// on one opens, and `cosmicbar toggle <member>` with it, depends on the
/// [`GroupLayout`]. A module placed in a group is reached through it, so it is
/// not also placed on its own.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    /// The cells, left to right.
    pub members: Vec<ModuleId>,
    /// How the popup is laid out. Defaults to `quick` for a group named
    /// `status` and `tabs` for any other.
    #[serde(default)]
    pub layout: Option<GroupLayout>,
}

/// The shape of a group's popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GroupLayout {
    /// Quick settings: the island ends in a control-center cell of the
    /// group's own, which opens the control center: tiles for what is on or
    /// off and sliders for levels in one column, and a member's menu in a
    /// second beside it when one is asked for. A member's cell opens that
    /// member's own popup. A member that is only a switch, with no popup of
    /// its own, is its tile, and shows on the bar only while it is on.
    Quick,
    /// One tab per member; a member's cell opens the popup on its tab. cpu,
    /// memory and gpu tabs share a history chart and one process table.
    Tabs,
}

impl GroupLayout {
    /// Whether a quick-settings group can hold `member`. Quick settings are
    /// the system's switches and levels: what is playing and what another
    /// program draws have popups of their own, and a quick group's popup would
    /// show theirs as its expanded part. Such a member is dropped from the
    /// group, with a warning, so it can never leak into that popup.
    pub fn quick_holds(member: ModuleId) -> bool {
        !matches!(member, ModuleId::Mpris | ModuleId::Extension(_))
    }
}

/// A declared group, as the bar uses it.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub id: ModuleId,
    pub layout: GroupLayout,
    pub members: Vec<ModuleId>,
}

/// Scope of the taskbar strip. The taskbar popup is not affected: it always
/// lists every window on the output, grouped by workspace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskbarScope {
    /// Every window on the bar's own output, workspace by workspace in index
    /// order. Switching workspace then rearranges nothing.
    #[default]
    Output,
    /// Only the windows of the workspace currently visible on that output.
    Workspace,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // Measured off the bar this replaces: waybar's strip is 24 logical
            // pixels tall, and its digits carry 15 physical pixels of ink at
            // this monitor's 1.5 scale. `styles/fonts.css` asked for 16px and
            // that is what lands, so the islands are pills and the text is the
            // same size the CSS asked for.
            height: 24,
            font_size: 16.0,
            font_weight_bold: true,
            font: None,
            icon_font: "CommitMono Nerd Font Mono".into(),
            palette: "system".into(),
            terminal_asked: None,
            // Resolved by `indexed`.
            terminal: Terminal::resolve(Some(&CommandLine::Program("xterm".into()))),
            launcher_asked: None,
            launcher: None,
            launcher_icon: None,
            time_format: "%H:%M".into(),
            date_format: crate::modules::date::DEFAULT_FORMAT.into(),
            overlay_layer: false,
            outputs: Vec::new(),
            // waybar's taskbar listed every toplevel the compositor handed it
            // and had no notion of a workspace to filter by, so the whole
            // display's windows is the behaviour being replaced.
            taskbar_scope: TaskbarScope::Output,
            // Resolved by `indexed`: on, as no taskbar is placed.
            workspace_windows: true,
            windows_asked: None,
            workspace_title: false,
            removed_next_event: None,
            // The machine readings, and the clock with what is waiting on the
            // user, as two islands in the middle; the switches and levels as
            // one island on the right, ending in the control center's cell;
            // see `default_groups`.
            left: vec![ModuleId::Launcher, ModuleId::Workspaces],
            center: vec![
                ModuleId::group(SYSTEM),
                ModuleId::Date,
                ModuleId::Time,
                ModuleId::Updates,
                ModuleId::Notifications,
                ModuleId::Tray,
            ],
            right: vec![
                ModuleId::Mpris,
                ModuleId::group(STATUS),
                ModuleId::Battery,
                ModuleId::Power,
            ],
            // Nothing by default: an extension is another program, and the
            // shipped bar spawns none.
            extensions: Vec::new(),
            overflow_priority: HashMap::new(),
            groups: default_groups(),
            resolved: Vec::new(),
            placed: 0,
        }
        .indexed()
    }
}

/// Whether a strftime format renders seconds or anything finer.
fn shows_seconds(format: &str) -> bool {
    let mut chars = format.chars();
    while let Some(char) = chars.next() {
        if char != '%' {
            continue;
        }
        // Flags, a padding width and a precision sit between `%` and the
        // directive itself: `%-S`, `%_3S`, `%.3f`.
        let directive = chars
            .by_ref()
            .find(|char| !matches!(char, '-' | '_' | '^' | '#' | '.' | ':' | '0'..='9'));
        // `%T`, `%r`, `%X` and `%c` are compounds that include the seconds.
        if matches!(
            directive,
            Some('S' | 's' | 'f' | 'N' | 'T' | 'r' | 'X' | 'c')
        ) {
            return true;
        }
    }
    false
}

/// Name of the shipped tabs group of machine readings.
const SYSTEM: &str = "system";
/// Name of the shipped quick-settings group.
const STATUS: &str = "status";

/// The groups every config declares unless it declares one of the same name:
/// what the shipped layout places, and what a layout of the user's own can
/// place by name without writing the members out.
fn default_groups() -> BTreeMap<String, Group> {
    BTreeMap::from([
        (
            SYSTEM.to_owned(),
            Group {
                members: vec![ModuleId::Cpu, ModuleId::Memory, ModuleId::Gpu],
                layout: None,
            },
        ),
        (
            STATUS.to_owned(),
            Group {
                members: vec![
                    ModuleId::Network,
                    ModuleId::Bluetooth,
                    ModuleId::Volume,
                    ModuleId::Brightness,
                    ModuleId::IdleInhibitor,
                ],
                layout: None,
            },
        ),
    ])
}

impl Config {
    pub fn path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("cosmicbar").join("config.toml")
    }

    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => match Self::parse(&text) {
                Ok(config) => {
                    log::info!("loaded {}", path.display());
                    if config.removed_next_event.is_some() {
                        log::warn!(
                            "{}: `next_event` was removed (the calendar popup's agenda \
                             replaces it); ignoring it",
                            path.display()
                        );
                    }
                    Self::indexed(config)
                }
                Err(error) => {
                    log::error!("{}: {error}; using defaults", path.display());
                    Self::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                log::error!("{}: {error}; using defaults", path.display());
                Self::default()
            }
        }
    }

    fn parse(text: &str) -> anyhow::Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        // A `groups` table in the file replaces the default map wholesale, so
        // the shipped groups it does not name by name come back here.
        for (name, group) in default_groups() {
            config.groups.entry(name).or_insert(group);
        }
        // The layer protocol represents the exclusive zone as a signed i32,
        // and zero height is invalid when top and bottom are not both anchored.
        anyhow::ensure!(
            config.height > 0 && config.height <= i32::MAX as u32,
            "height must be positive and fit the layer surface exclusive zone"
        );
        anyhow::ensure!(
            config.font_size.is_finite() && config.font_size > 0.0,
            "font_size must be finite and positive"
        );
        for (key, format) in [
            ("time_format", &config.time_format),
            ("date_format", &config.date_format),
        ] {
            // Formatting is where jiff finds a bad directive, and a Display
            // that fails panics in `to_string`; better to refuse the file.
            jiff::fmt::strtime::format(format.as_bytes(), &jiff::Zoned::now())
                .map_err(|error| anyhow::anyhow!("{key}: {error}"))?;
        }
        for (key, command) in [
            ("terminal", &config.terminal_asked),
            ("launcher", &config.launcher_asked),
        ] {
            let empty = match command {
                Some(CommandLine::Program(program)) => program.is_empty(),
                Some(CommandLine::Argv(argv)) => match argv.first() {
                    Some(program) => program.is_empty(),
                    // An empty launcher list is how to leave the entry out.
                    None => key == "terminal",
                },
                None => false,
            };
            anyhow::ensure!(!empty, "{key} needs a program");
            // `"rofi -show drun"` would be looked up as one program's name,
            // not found, and quietly leave the entry out.
            if let Some(CommandLine::Program(program)) = command {
                anyhow::ensure!(
                    !program.contains(char::is_whitespace),
                    "{key} = {program:?} is one program's name; write a command with \
                     arguments as a list, such as {:?}",
                    program.split_whitespace().collect::<Vec<_>>()
                );
            }
        }
        for (name, group) in &config.groups {
            anyhow::ensure!(!name.is_empty(), "a group needs a name");
            // A group is a popup of its own, and the `⋯` cell holds groups:
            // neither can sit inside one.
            if let Some(member) = group
                .members
                .iter()
                .find(|member| matches!(member, ModuleId::Group(_) | ModuleId::Overflow))
            {
                anyhow::bail!("group `{name}`: `{}` cannot be a member", member.name());
            }
        }
        Ok(config)
    }

    /// Modification time of the config file, if it exists.
    fn stamp() -> Option<std::time::SystemTime> {
        std::fs::metadata(Self::path())
            .ok()
            .and_then(|meta| meta.modified().ok())
    }

    /// The directory the config file lives in.
    fn dir() -> PathBuf {
        Self::path()
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Reload the layout when the config file changes, so editing it does not
    /// mean restarting the bar. The kernel reports the write; nothing here runs
    /// on an interval unless inotify itself is unavailable.
    pub fn watch() -> cosmic::iced::Subscription<crate::bar::Message> {
        cosmic::iced::Subscription::run(|| {
            cosmic::iced::stream::channel(1, async move |mut sender| {
                match Self::inotify() {
                    Ok(events) => Self::on_events(events, &mut sender).await,
                    // inotify instances and watches are per-user limits that
                    // another program can exhaust. A bar that stops noticing
                    // config edits is worse than a `stat` every two seconds.
                    Err(error) => {
                        log::warn!(
                            "watching {}: {error}; polling instead",
                            Self::path().display()
                        );
                        Self::on_stamp(&mut sender).await;
                    }
                }
            })
        })
    }

    /// inotify for the config file, watching its *directory*: an editor saves by
    /// writing a temporary file and renaming it over the target, so the inode a
    /// watch on the file would hold is not the inode that ends up on disk. A
    /// directory watch survives that, and reports a config written for the first
    /// time. `~/.config` is watched as well, for the one thing the directory
    /// watch cannot report: that directory itself appearing.
    fn inotify() -> std::io::Result<EventStream<[u8; 1024]>> {
        let dir = Self::dir();
        let inotify = Inotify::init()?;
        let mut watches = inotify.watches();
        let watched = watches.add(&dir, FILE_EVENTS);
        let parent = match dir.parent() {
            Some(parent) => watches.add(parent, DIR_EVENTS).is_ok(),
            None => false,
        };
        // A config directory that does not exist yet is not a failure: the
        // parent watch reports it appearing and the watch is added then. Neither
        // directory existing is, because there is nothing to hang a watch on.
        if let Err(error) = watched
            && !parent
        {
            return Err(error);
        }
        inotify.into_event_stream([0; 1024])
    }

    /// One reload per save, whatever burst of events the editor produced.
    async fn on_events(
        mut events: EventStream<[u8; 1024]>,
        sender: &mut cosmic::iced::futures::channel::mpsc::Sender<crate::bar::Message>,
    ) {
        let dir = Self::dir();
        let name = dir.file_name().map(OsStr::to_owned);
        // `path` is two components joined onto a base, so it always has a file
        // name; without one there is no file to watch for.
        let Some(file) = Self::path().file_name().map(OsStr::to_owned) else {
            return;
        };
        loop {
            // Wait for the config file, ignoring the rest of the directory.
            loop {
                match events.next().await {
                    Some(Ok(event)) => {
                        let directory = Self::rearm(&event, &dir, name.as_deref(), &events);
                        if directory || event.name.as_deref() == Some(file.as_os_str()) {
                            break;
                        }
                    }
                    // A read error, or the instance closing: no watch, and so no
                    // reloads. The bar keeps the config it has.
                    Some(Err(error)) => {
                        log::warn!("watching {}: {error}", dir.display());
                        return;
                    }
                    None => return,
                }
            }
            // A save is several events - the temporary file, the rename over the
            // target, an editor's backup - and each one would cost a relayout.
            while let Ok(Some(Ok(event))) = tokio::time::timeout(COALESCE, events.next()).await {
                Self::rearm(&event, &dir, name.as_deref(), &events);
            }
            log::info!("{} changed; reloading", Self::path().display());
            if sender
                .send(crate::bar::Message::Control(
                    crate::control::Command::Reload,
                ))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    /// Re-arm the directory watch when the config directory itself appears, and
    /// say whether the event was about it.
    ///
    /// A directory that is created, or replaced by a rename, is a different inode
    /// from the one the previous watch held, and inotify drops a watch with its
    /// inode. `add` is keyed by inode, so re-adding a watch that is still live
    /// costs a syscall and changes nothing. What moved in may contain a config,
    /// which is why this is also a reason to reload.
    fn rearm(
        event: &EventOwned,
        dir: &std::path::Path,
        name: Option<&OsStr>,
        events: &EventStream<[u8; 1024]>,
    ) -> bool {
        if name.is_none() || event.name.as_deref() != name {
            return false;
        }
        if let Err(error) = events.watches().add(dir, FILE_EVENTS) {
            log::debug!("watching {}: {error}", dir.display());
        }
        true
    }

    /// The fallback when inotify is unavailable: one `stat` every two seconds.
    async fn on_stamp(
        sender: &mut cosmic::iced::futures::channel::mpsc::Sender<crate::bar::Message>,
    ) {
        let mut seen = Self::stamp();
        loop {
            tokio::time::sleep(POLL).await;
            let stamp = Self::stamp();
            if stamp == seen {
                continue;
            }
            seen = stamp;
            log::info!("{} changed; reloading", Self::path().display());
            if sender
                .send(crate::bar::Message::Control(
                    crate::control::Command::Reload,
                ))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    pub fn palette(&self) -> crate::theme::Palette {
        crate::theme::Palette::by_name(&self.palette)
    }

    /// Whether a placed cell renders seconds, so the bar must tick every
    /// second.
    pub fn clock_shows_seconds(&self) -> bool {
        (self.wants(ModuleId::Time) && shows_seconds(&self.time_format))
            || (self.wants(ModuleId::Date) && shows_seconds(&self.date_format))
    }

    pub fn wants_output(&self, name: Option<&str>) -> bool {
        self.outputs.is_empty()
            || name.is_some_and(|name| self.outputs.iter().any(|wanted| wanted == name))
    }

    /// Every module placed in any region, in layout order: a placed group and
    /// then its members.
    pub fn modules(&self) -> impl Iterator<Item = ModuleId> + '_ {
        self.left
            .iter()
            .chain(self.center.iter())
            .chain(self.right.iter())
            .flat_map(|&id| std::iter::once(id).chain(self.members(id).iter().copied()))
    }

    /// Where the center region splits into the halves whose gap sits on the
    /// bar's midline, as an index into `center`: before the configured island
    /// [`crate::regions::split`] picks. `None` for a center of fewer than two
    /// islands, which is centered whole.
    ///
    /// Read off the config, not off what shows: a module that is hidden (no
    /// media playing) or folded leaves the boundary where it is, so the other
    /// side's islands never cross the midline when it comes and goes.
    pub fn center_split(&self) -> Option<usize> {
        let islands = || {
            let mut open = None;
            self.center
                .iter()
                .enumerate()
                .filter_map(move |(index, id)| {
                    let island = id.island();
                    let joins = island.joins(open);
                    if !joins {
                        open = Some(island.opened());
                    }
                    (!joins).then_some(index)
                })
        };
        match crate::regions::split(islands().count()) {
            0 => None,
            at => islands().nth(at),
        }
    }

    /// A group's members, left to right; empty for anything that is not a
    /// declared group.
    pub fn members(&self, group: ModuleId) -> &[ModuleId] {
        self.group(group).map_or(&[], |group| &group.members)
    }

    /// The most cells `id` draws on the bar: a group's members, and a quick
    /// group's own control-center cell after them; one for anything else.
    pub fn cells(&self, id: ModuleId) -> usize {
        match self.group(id) {
            Some(group) => group.members.len() + usize::from(group.layout == GroupLayout::Quick),
            None => 1,
        }
    }

    /// A declared group, placed or not.
    pub fn group(&self, group: ModuleId) -> Option<&Resolved> {
        match group {
            ModuleId::Group(_) => self.resolved.iter().find(|resolved| resolved.id == group),
            _ => None,
        }
    }

    /// Every declared group.
    pub fn groups(&self) -> &[Resolved] {
        &self.resolved
    }

    /// The placed group `member` is drawn in, if any. A module named by two
    /// groups belongs to the first one placed.
    pub fn group_of(&self, member: ModuleId) -> Option<ModuleId> {
        self.left
            .iter()
            .chain(self.center.iter())
            .chain(self.right.iter())
            .copied()
            .find(|&id| self.members(id).contains(&member))
    }

    /// The placed group whose popup `member`'s click opens: a tabs group, on
    /// `member`'s tab. A quick group's members open their own popups, and the
    /// group's own cell opens the control center.
    pub fn opened_by(&self, member: ModuleId) -> Option<ModuleId> {
        self.group_of(member).filter(|&group| {
            self.group(group)
                .is_some_and(|group| group.layout == GroupLayout::Tabs)
        })
    }

    /// The placed built-in modules, as a bitmask. Both callers of this are
    /// construction sites: the mask is derived from the placement lists, and
    /// `wants` asserts in debug builds that it still agrees with them.
    fn mask(&self) -> u64 {
        debug_assert!(
            ModuleId::ALL.len() <= u64::BITS as usize,
            "more built-in modules than bits in the placed mask"
        );
        self.modules()
            .filter_map(ModuleId::bit)
            .fold(0, |mask, bit| mask | 1 << bit)
    }

    fn indexed(mut self) -> Self {
        self.resolved = self
            .groups
            .iter()
            .map(|(name, group)| {
                let layout = group.layout.unwrap_or(match name.as_str() {
                    STATUS => GroupLayout::Quick,
                    _ => GroupLayout::Tabs,
                });
                let mut members = group.members.clone();
                if layout == GroupLayout::Quick {
                    members.retain(|&member| {
                        let held = GroupLayout::quick_holds(member);
                        if !held {
                            log::warn!(
                                "group `{name}`: quick settings cannot hold `{}`; place it on \
                                 its own",
                                member.name()
                            );
                        }
                        held
                    });
                }
                Resolved {
                    id: ModuleId::group(name),
                    layout,
                    members,
                }
            })
            .collect();
        self.placed = self.mask();
        self.terminal = Terminal::resolve(self.terminal_asked.as_ref());
        self.launcher = crate::programs::launcher(self.launcher_asked.as_ref());
        // The strip takes the taskbar's place on the left rather than sitting
        // beside it, unless the file says otherwise.
        self.workspace_windows = self
            .windows_asked
            .unwrap_or_else(|| !self.wants(ModuleId::Taskbar));
        self
    }

    pub fn wants(&self, module: ModuleId) -> bool {
        debug_assert_eq!(
            self.placed,
            self.mask(),
            "the placed mask is stale: a placement list changed after construction"
        );
        match module.bit() {
            Some(bit) => self.placed & 1 << bit != 0,
            // An extension is named by the config, so it has no bit; there are
            // as many declared extensions as the user asked for and no more.
            None => self.modules().any(|placed| placed == module),
        }
    }

    /// The declaration behind an extension module, if the config still has one.
    pub fn extension(&self, module: ModuleId) -> Option<&Extension> {
        self.extensions
            .iter()
            .find(|entry| ModuleId::extension(&entry.name) == module)
    }
}

#[cfg(test)]
impl Config {
    /// A config as `load` would build it from `text`.
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        Self::parse(text).map(Self::indexed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_places_its_members_and_answers_for_them() {
        let config = Config::from_toml(
            r#"
            left = []
            center = []
            right = ["group:status", "power"]
            [groups.status]
            members = ["network", "volume"]
            [groups.system]
            members = ["cpu"]
            "#,
        )
        .unwrap();
        let status = ModuleId::group("status");
        let system = ModuleId::group("system");
        assert_eq!(
            config.modules().collect::<Vec<_>>(),
            [status, ModuleId::Network, ModuleId::Volume, ModuleId::Power]
        );
        assert!(config.wants(ModuleId::Volume) && config.wants(status));
        // Declared but not placed: its members are not on the bar.
        assert!(!config.wants(ModuleId::Cpu) && !config.wants(system));
        assert_eq!(config.group_of(ModuleId::Volume), Some(status));
        // A quick group's member opens its own popup, not the group's.
        assert_eq!(config.opened_by(ModuleId::Volume), None);
        assert_eq!(config.group_of(ModuleId::Cpu), None);
        assert_eq!(config.group_of(ModuleId::Power), None);
        assert_eq!(config.group(status).unwrap().layout, GroupLayout::Quick);
        assert_eq!(config.group(system).unwrap().layout, GroupLayout::Tabs);
    }

    /// The layout of a field report where a grouped gpu read "off" and the mlq
    /// cell was missing. Both came from the machine, not the groups: the dGPU
    /// had runtime-suspended and mlq's queue had drained, and the ungrouped
    /// layout drew the same. This pins down that groups gate neither the
    /// samplers of their members nor an extension placed beside them.
    #[test]
    fn groups_gate_neither_their_members_samplers_nor_a_neighbouring_extension() {
        let config = Config::from_toml(
            r#"
            center = ["group:system", "workspaces", "date", "time"]
            right = ["extension:mlq", "mpris", "group:status", "battery", "power"]
            [groups.status]
            members = ["network", "bluetooth", "volume", "brightness", "idle_inhibitor", "updates"]
            [groups.system]
            members = ["cpu", "memory", "gpu"]
            [[extensions]]
            name = "mlq"
            command = ["mlq-cell"]
            "#,
        )
        .unwrap();
        let mlq = ModuleId::extension("mlq");
        for member in [ModuleId::Cpu, ModuleId::Memory, ModuleId::Gpu] {
            assert!(config.wants(member), "{member:?} is not sampled");
        }
        assert!(config.wants(mlq));
        assert_eq!(config.group_of(mlq), None);
        let mut modules = crate::modules::Modules::default();
        modules.sync_extensions(&config);
        let ModuleId::Extension(index) = mlq else {
            unreachable!()
        };
        assert!(modules.extensions.contains_key(&index));
    }

    #[test]
    fn center_splits_at_the_configured_island_nearest_its_middle() {
        let split = |center: &str| {
            Config::from_toml(&format!("center = {center}"))
                .unwrap()
                .center_split()
        };
        // The shipped center: the system group, then the clock's island.
        assert_eq!(Config::default().center_split(), Some(1));
        assert_eq!(split(r#"["date", "time"]"#), None);
        assert_eq!(split("[]"), None);
        // Mpris draws nothing while nothing plays, but the boundary is the
        // config's: the system group stays right of it either way.
        assert_eq!(
            split(r#"["mpris", "group:system", "date", "time"]"#),
            Some(1)
        );
        // A continuation after a module that paints no island opens its own.
        assert_eq!(split(r#"["mpris", "time", "date"]"#), Some(1));
        assert_eq!(
            split(r#"["cpu", "memory", "date", "time", "updates"]"#),
            Some(1)
        );
        assert_eq!(split(r#"["cpu", "memory", "gpu", "date"]"#), Some(2));
    }

    #[test]
    fn ships_the_workspace_strip_left_and_two_groups() {
        let shipped = Config::default();
        let empty = Config::from_toml("").unwrap();
        let system = ModuleId::group("system");
        let status = ModuleId::group("status");
        for config in [&shipped, &empty] {
            assert!(config.workspace_windows);
            assert_eq!(config.left, [ModuleId::Launcher, ModuleId::Workspaces]);
            assert_eq!(
                config.center,
                [
                    system,
                    ModuleId::Date,
                    ModuleId::Time,
                    ModuleId::Updates,
                    ModuleId::Notifications,
                    ModuleId::Tray
                ]
            );
            assert_eq!(
                config.right,
                [ModuleId::Mpris, status, ModuleId::Battery, ModuleId::Power]
            );
            assert_eq!(
                config.members(system),
                [ModuleId::Cpu, ModuleId::Memory, ModuleId::Gpu]
            );
            assert_eq!(
                config.members(status),
                [
                    ModuleId::Network,
                    ModuleId::Bluetooth,
                    ModuleId::Volume,
                    ModuleId::Brightness,
                    ModuleId::IdleInhibitor,
                ]
            );
            assert_eq!(config.group(system).unwrap().layout, GroupLayout::Tabs);
            assert_eq!(config.group(status).unwrap().layout, GroupLayout::Quick);
            // The taskbar is opt-in now; the strip on the left replaces it.
            assert!(!config.wants(ModuleId::Taskbar));
            assert!(config.wants(ModuleId::Workspaces) && config.wants(ModuleId::Updates));
            assert_eq!(config.group_of(ModuleId::Notifications), None);
            assert_eq!(config.group_of(ModuleId::Gpu), Some(system));
            assert_eq!(config.opened_by(ModuleId::Gpu), Some(system));
            assert_eq!(config.opened_by(ModuleId::Network), None);
        }
    }

    #[test]
    fn the_workspace_strip_holds_windows_unless_a_taskbar_already_does() {
        let windows = |text: &str| Config::from_toml(text).unwrap().workspace_windows;
        assert!(windows(r#"left = ["workspaces"]"#));
        assert!(!windows(r#"left = ["workspaces", "taskbar"]"#));
        // Said outright, it is what the file says either way.
        assert!(windows(
            "left = [\"workspaces\", \"taskbar\"]\nworkspace_windows = true"
        ));
        assert!(!windows("workspace_windows = false"));
    }

    #[test]
    fn a_declared_group_replaces_the_shipped_one_of_its_name_only() {
        let config = Config::from_toml(
            r#"
            left = ["group:mine"]
            center = ["group:system"]
            right = ["group:status"]
            [groups.status]
            members = ["volume", "battery"]
            [groups.mine]
            members = ["time"]
            "#,
        )
        .unwrap();
        let status = ModuleId::group("status");
        // Replaced by name, members and all: nothing of the shipped one stays.
        assert_eq!(
            config.members(status),
            [ModuleId::Volume, ModuleId::Battery]
        );
        assert!(!config.wants(ModuleId::Network));
        assert_eq!(config.group(status).unwrap().layout, GroupLayout::Quick);
        // Not declared, so placing it by name places the shipped one.
        assert_eq!(
            config.members(ModuleId::group("system")),
            [ModuleId::Cpu, ModuleId::Memory, ModuleId::Gpu]
        );
        assert!(config.wants(ModuleId::Gpu));
        // A new name is added beside the shipped groups.
        assert_eq!(config.members(ModuleId::group("mine")), [ModuleId::Time]);
        assert_eq!(config.groups().len(), 3);
    }

    #[test]
    fn shipped_groups_left_unplaced_put_nothing_on_the_bar() {
        let config = Config::from_toml(
            r#"
            left = []
            center = ["time"]
            right = []
            "#,
        )
        .unwrap();
        assert_eq!(config.modules().collect::<Vec<_>>(), [ModuleId::Time]);
        assert!(!config.wants(ModuleId::Volume) && !config.wants(ModuleId::Cpu));
        assert_eq!(config.group_of(ModuleId::Volume), None);
    }

    #[test]
    fn quick_settings_hold_no_media_or_extensions() {
        let config = Config::from_toml(
            r#"
            right = ["group:status", "group:media"]
            [groups.status]
            members = ["mpris", "volume", "extension:mlq"]
            [groups.media]
            members = ["mpris", "extension:mlq"]
            [[extensions]]
            name = "mlq"
            command = ["mlq-cell"]
            "#,
        )
        .unwrap();
        assert_eq!(
            config.members(ModuleId::group("status")),
            [ModuleId::Volume]
        );
        // A tabs group shows each member's own popup as a tab, so it may.
        assert_eq!(
            config.members(ModuleId::group("media")),
            [ModuleId::Mpris, ModuleId::extension("mlq")]
        );
    }

    #[test]
    fn a_config_written_for_the_next_event_chip_still_loads() {
        for value in ["true", "false", "\"yes\""] {
            let config = Config::from_toml(&format!("next_event = {value}\nheight = 30"))
                .unwrap_or_else(|error| panic!("next_event = {value}: {error}"));
            assert!(config.removed_next_event.is_some());
            assert_eq!(config.height, 30, "the rest of the file still applies");
        }
        assert!(
            Config::from_toml("height = 30")
                .unwrap()
                .removed_next_event
                .is_none()
        );
        // Any other unknown key is still a mistake worth refusing.
        assert!(Config::parse("next_events = true").is_err());
    }

    #[test]
    fn groups_do_not_nest_or_hold_the_overflow_cell() {
        for member in ["group:other", "overflow"] {
            let text = format!("[groups.status]\nmembers = [\"{member}\"]");
            assert!(Config::parse(&text).is_err(), "{member}");
        }
        assert!(Config::parse("[groups.status]\nmembers = []\nlayout = \"grid\"").is_err());
        assert!(Config::parse("[groups.x]\nmembers = [\"cpu\"]\nlayout = \"quick\"").is_ok());
    }

    #[test]
    fn rejects_invalid_geometry() {
        for text in [
            "height = 0",
            "height = 2147483648",
            "font_size = 0.0",
            "font_size = -1.0",
            "font_size = nan",
            "font_size = inf",
            "font_size = -inf",
        ] {
            assert!(Config::parse(text).is_err(), "{text}");
        }
        assert!(Config::parse("height = 1\nfont_size = 0.5").is_ok());
        assert!(Config::parse("height = 2147483647\nfont_size = 1000.0").is_ok());
    }

    #[test]
    fn reads_the_programs_fonts_and_formats() {
        let config = Config::from_toml(
            r#"
            terminal = ["ptyxis", "--"]
            launcher = "fuzzel"
            launcher_icon = "λ"
            font = "Inter"
            icon_font = "Symbols Nerd Font"
            time_format = "%I:%M %p"
            date_format = "%a %d"
            "#,
        )
        .unwrap();
        assert_eq!(config.terminal.to_string(), "ptyxis --");
        assert_eq!(config.launcher.as_deref(), Some(&["fuzzel".to_owned()][..]));
        assert_eq!(config.launcher_icon.as_deref(), Some("λ"));
        assert_eq!(config.font.as_deref(), Some("Inter"));
        assert_eq!(config.icon_font, "Symbols Nerd Font");
        assert_eq!(&*config.time_format, "%I:%M %p");
        assert_eq!(&*config.date_format, "%a %d");
        assert_eq!(
            Config::from_toml("launcher = []").unwrap().launcher,
            None,
            "an empty list turns the launcher entry off"
        );
    }

    #[test]
    fn rejects_unusable_programs_and_formats() {
        for text in [
            "terminal = \"\"",
            "terminal = []",
            "terminal = [\"\", \"-e\"]",
            "launcher = \"\"",
            "launcher = [\"\"]",
            "launcher = \"rofi -show drun\"",
            "terminal = \"kitty -e\"",
            "time_format = \"%K\"",
            "date_format = \"%\"",
        ] {
            assert!(Config::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_clock_ticks_each_second_only_when_it_shows_seconds() {
        for format in [
            "%H:%M:%S", "%T", "%-S", "%_2S", "%r", "%X", "%c", "%s", "%.3f",
        ] {
            assert!(shows_seconds(format), "{format}");
        }
        for format in ["%H:%M", "%I:%M %p", "%%S", "%:z", "seconds", "%-M"] {
            assert!(!shows_seconds(format), "{format}");
        }
        let config = |text: &str| Config::from_toml(text).unwrap().clock_shows_seconds();
        assert!(config("time_format = \"%T\""));
        assert!(!config("time_format = \"%H:%M\""));
        assert!(
            !config("time_format = \"%T\"\nleft = []\ncenter = []\nright = []"),
            "a clock that is not placed does not tick"
        );
    }
}
