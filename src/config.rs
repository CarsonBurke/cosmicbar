//! Declarative bar configuration: `$XDG_CONFIG_HOME/cosmicbar/config.toml`.
//!
//! A malformed or missing config never prevents the bar from coming up; the
//! defaults below are the shipped layout.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::Duration;

use cosmic::iced::futures::{SinkExt, StreamExt};
use inotify::{EventOwned, EventStream, Inotify, WatchMask};
use serde::Deserialize;

use crate::modules::ModuleId;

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
    /// Palette name: `system`, `catppuccin-mocha`, or `catppuccin-latte`.
    pub palette: String,
    /// Terminal used by modules that open a TUI.
    pub terminal: String,
    /// Put the bar on the overlay layer instead of top (top is normal).
    pub overlay_layer: bool,
    /// Outputs to place a bar on; empty means every output.
    pub outputs: Vec<String>,
    /// Which windows the taskbar strip lists: `output` for every window on
    /// this bar's display, workspace by workspace, or `workspace` for only
    /// the windows of the workspace that display is showing right now.
    pub taskbar_scope: TaskbarScope,
    /// Draw each workspace as a capsule holding its windows' icons, in column
    /// order, instead of a dot. The separate `taskbar` module keeps working.
    pub workspace_windows: bool,
    /// With `workspace_windows`, show the title of the window each output is
    /// showing next to its strip, on outputs wide enough to spare the room.
    pub workspace_title: bool,
    /// Show the next calendar event, within the hour or running now, as a chip
    /// at the end of the date's island. Off by default because it is the one
    /// thing that keeps a calendar connection open while the popup is shut.
    pub next_event: bool,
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
    /// name, as `group:<name>`; see [`Group`].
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
/// Each member keeps its own cell, wheel and right-click; a left click on any
/// of them opens the group's popup with that member's part of it expanded, and
/// `cosmicbar toggle <member>` does the same. A module placed in a group is
/// reached through it, so it is not also placed on its own.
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
    /// Quick settings: tiles for what is on or off, sliders for levels, and the
    /// clicked member's own section below them.
    Quick,
    /// One tab per member, the clicked one selected. cpu, memory and gpu tabs
    /// share a history chart and one process table.
    Tabs,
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
            palette: "system".into(),
            terminal: "kitty".into(),
            overlay_layer: false,
            outputs: Vec::new(),
            // waybar's taskbar listed every toplevel the compositor handed it
            // and had no notion of a workspace to filter by, so the whole
            // display's windows is the behaviour being replaced.
            taskbar_scope: TaskbarScope::Output,
            // Opt-in: the dots are the waybar behaviour being replaced, and a
            // layout that places the taskbar as well would show every window
            // twice.
            workspace_windows: false,
            workspace_title: false,
            next_event: false,
            // The layout this replaced: `~/.config/waybar/config.jsonc`
            // modules-left/center/right, module for module — with the workspace
            // dots moved off the left edge of the centre group, where they now
            // sit between the machine readings and the clock.
            left: vec![ModuleId::Launcher, ModuleId::Taskbar],
            center: vec![
                ModuleId::Cpu,
                ModuleId::Memory,
                ModuleId::Gpu,
                ModuleId::Workspaces,
                ModuleId::IdleInhibitor,
                ModuleId::Date,
                ModuleId::Time,
                ModuleId::Network,
                ModuleId::Bluetooth,
                ModuleId::Updates,
                ModuleId::Notifications,
                ModuleId::Tray,
            ],
            right: vec![
                ModuleId::Mpris,
                ModuleId::Volume,
                ModuleId::Brightness,
                ModuleId::Battery,
                ModuleId::Power,
            ],
            // Nothing by default: an extension is another program, and the
            // shipped bar spawns none.
            extensions: Vec::new(),
            overflow_priority: HashMap::new(),
            groups: BTreeMap::new(),
            resolved: Vec::new(),
            placed: 0,
        }
        .indexed()
    }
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
        let config: Self = toml::from_str(text)?;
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

    /// A group's members, left to right; empty for anything that is not a
    /// declared group.
    pub fn members(&self, group: ModuleId) -> &[ModuleId] {
        self.group(group).map_or(&[], |group| &group.members)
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
            .map(|(name, group)| Resolved {
                id: ModuleId::group(name),
                layout: group.layout.unwrap_or(match name.as_str() {
                    "status" => GroupLayout::Quick,
                    _ => GroupLayout::Tabs,
                }),
                members: group.members.clone(),
            })
            .collect();
        self.placed = self.mask();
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
}
