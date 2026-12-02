//! Distro button, replacing waybar's `custom/distro` badge and
//! `custom/trigger` (`on-click: walker`).
//!
//! Waybar could only fire one command per click, so the badge was decorative
//! and the launcher lived on a second module. Here the badge *is* the button:
//! it opens a quick-launch card whose first entry is the session launcher, and
//! entries whose binary is missing are left out instead of failing silently.
//!
//! Everything is started in its own process group with no stdio and reaped in
//! the background, so a launched app is never a child the bar has to wait on.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, RwLock};

use cosmic::Element;
use cosmic::app::Task;
use cosmic::iced::{Alignment, Subscription};

use crate::bar::Message;
use crate::modules::{Ctx, ModuleEvent};
use crate::popup::{self, Card};
use crate::theme::Island;

/// waybar: `#custom-trigger` sits directly on the bar background.
pub const ISLAND: Island = Island::Flat;

/// nf-linux logos by `/etc/os-release` `ID`. `ID_LIKE` is tried after `ID`,
/// so a derivative this table does not know still gets its parent's mark.
const LOGOS: &[(&str, &str)] = &[
    ("almalinux", "\u{f31d}"),
    ("alpine", "\u{f300}"),
    ("arch", "\u{f303}"),
    ("archcraft", "\u{f345}"),
    ("arcolinux", "\u{f346}"),
    ("artix", "\u{f31f}"),
    ("cachyos", "\u{f385}"),
    ("centos", "\u{f304}"),
    ("debian", "\u{f306}"),
    ("deepin", "\u{f321}"),
    ("devuan", "\u{f307}"),
    ("elementary", "\u{f309}"),
    ("endeavouros", "\u{f322}"),
    ("fedora", "\u{f30a}"),
    ("garuda", "\u{f337}"),
    ("gentoo", "\u{f30d}"),
    ("guix", "\u{f325}"),
    ("kali", "\u{f327}"),
    ("linuxmint", "\u{f30e}"),
    ("mageia", "\u{f310}"),
    ("manjaro", "\u{f312}"),
    ("neon", "\u{f331}"),
    ("nixos", "\u{f313}"),
    ("nobara", "\u{f380}"),
    ("opensuse", "\u{f314}"),
    ("opensuse-leap", "\u{f37e}"),
    ("opensuse-tumbleweed", "\u{f37d}"),
    ("parrot", "\u{f329}"),
    ("pop", "\u{f32a}"),
    ("postmarketos", "\u{f374}"),
    ("raspbian", "\u{f315}"),
    ("rhel", "\u{f316}"),
    ("rocky", "\u{f32b}"),
    ("slackware", "\u{f318}"),
    ("solus", "\u{f32d}"),
    ("ubuntu", "\u{f31b}"),
    ("void", "\u{f32e}"),
    ("zorin", "\u{f32f}"),
];

/// nf-linux-tux, for a distribution with no logo of its own in the font.
const TUX: &str = "\u{f31a}";

/// This distribution's logo, read once.
fn logo() -> &'static str {
    static LOGO: LazyLock<&'static str> = LazyLock::new(|| {
        let release = std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .unwrap_or_default();
        logo_for(&release)
    });
    *LOGO
}

fn logo_for(os_release: &str) -> &'static str {
    let field = |key: &str| {
        os_release
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(|value| value.trim().trim_matches(['"', '\'']))
            .unwrap_or_default()
    };
    let id = field("ID");
    std::iter::once(id)
        .chain(field("ID_LIKE").split_whitespace())
        .find_map(|id| {
            LOGOS
                .binary_search_by_key(&id, |(known, _)| known)
                .ok()
                .map(|index| LOGOS[index].1)
        })
        .unwrap_or(TUX)
}

/// What the card's entries were resolved with.
type Programs = (crate::programs::Terminal, Option<std::sync::Arc<[String]>>);

#[derive(Debug, Clone)]
pub enum Event {
    Launch(Vec<String>),
    Launched(Result<(), String>),
}

#[derive(Debug, Default)]
pub struct State {
    error: Option<String>,
    /// The card's entries, resolved once per opening for the programs they
    /// were resolved with: `popup` runs on every frame while the card is
    /// open, and resolving reads the `mimeapps.list` chain and desktop files.
    entries: RefCell<Option<(Programs, Vec<Entry>)>>,
}

impl State {
    /// Nothing to watch: the entries are decided by which binaries exist, and
    /// that is resolved once, lazily.
    pub fn subscription(&self, _open: bool) -> Subscription<Message> {
        Subscription::none()
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Launch(argv) => {
                self.error = None;
                Task::batch([
                    // The card has done its job; leaving it over the new window
                    // would be wrong.
                    Task::done(cosmic::Action::App(Message::ClosePopup)),
                    // Spawning happens inside the task: `tokio::process` needs
                    // the executor's runtime, which `update` does not run on.
                    Task::future(async move {
                        cosmic::Action::App(event_message(Event::Launched(
                            spawn_detached(&argv).map_err(|error| format!("{error:#}")),
                        )))
                    }),
                ])
            }
            Event::Launched(result) => {
                if let Err(error) = &result {
                    log::warn!("launch failed: {error}");
                }
                self.error = result.err();
                Task::none()
            }
        }
    }

    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let color = if self.error.is_some() {
            ctx.palette.red
        } else {
            ctx.palette.fg()
        };
        // The cell outlives this frame's `Ctx`, so a configured glyph is copied.
        let icon: std::borrow::Cow<'static, str> = match &ctx.launcher_icon {
            Some(icon) => icon.to_string().into(),
            None => logo().into(),
        };
        Some(
            crate::theme::glyph_only(icon, ctx.font_size)
                .class(cosmic::theme::Text::Color(color))
                .align_y(Alignment::Center)
                .into(),
        )
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        true
    }

    /// The card is coming on screen: resolve its entries afresh, so a newly
    /// installed app or a changed default browser shows up on the next look.
    pub fn opened(&mut self) {
        *self.entries.get_mut() = None;
    }

    fn entries(&self, ctx: &Ctx) -> Vec<Entry> {
        let mut cache = self.entries.borrow_mut();
        let programs = (ctx.terminal.clone(), ctx.launcher.clone());
        match &*cache {
            Some((resolved, entries)) if *resolved == programs => entries.clone(),
            _ => {
                let entries = entries(ctx);
                *cache = Some((programs, entries.clone()));
                entries
            }
        }
    }

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let mut menu = popup::column();
        for entry in self.entries(ctx) {
            let hint: Element<'_, Message> = popup::detail(entry.hint, ctx).into();
            menu = menu.push(popup::row(
                popup::split(
                    crate::theme::label(
                        entry.glyph,
                        entry.label,
                        ctx.body(),
                        cosmic::theme::Text::Color(ctx.palette.fg()),
                    ),
                    [hint],
                ),
                ctx.palette,
                Some(event_message(Event::Launch(entry.argv))),
            ));
        }
        Some(
            Card::new()
                .block(menu)
                .maybe(self.error.as_ref().map(|error| {
                    popup::detail(error.as_str(), ctx)
                        .class(cosmic::theme::Text::Color(ctx.palette.red))
                }))
                .build(),
        )
    }

    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }
}

fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Launcher(event))
}

#[derive(Debug, Clone)]
struct Entry {
    glyph: &'static str,
    label: String,
    /// What will actually run, so the card never lies about the binary.
    hint: String,
    argv: Vec<String>,
}

impl Entry {
    fn new(glyph: &'static str, label: &str, target: Target) -> Self {
        Self {
            glyph,
            label: label.to_string(),
            hint: target.hint,
            argv: target.argv,
        }
    }
}

/// A resolved launch target: the command line, plus the name of the thing it
/// starts, which is what the card shows under the role label.
struct Target {
    hint: String,
    argv: Vec<String>,
}

impl Target {
    /// A command line whose program is installed.
    fn command(argv: &[String]) -> Option<Self> {
        let program = argv.first()?;
        present(program).then(|| Self {
            hint: leaf(program).to_string(),
            argv: argv.to_vec(),
        })
    }

    /// A binary on `PATH`, or an absolute path to one.
    fn binary(program: &str) -> Option<Self> {
        present(program).then(|| Self {
            hint: leaf(program).to_string(),
            argv: vec![program.to_string()],
        })
    }

    /// A desktop entry, given as `helium.desktop` or `helium`.
    ///
    /// An AppImage, a flatpak, or anything else installed without a binary on
    /// `PATH` can only be started this way, and its `Exec` line is not the bar's
    /// to reimplement: `gio launch` (glib) and `gtk-launch` (gtk) already handle
    /// field codes, `TryExec`, `Terminal=true` and startup notification.
    fn desktop(id: &str) -> Option<Self> {
        let id = id.strip_suffix(".desktop").unwrap_or(id);
        let file = data_dirs()
            .map(|dir| dir.join("applications").join(format!("{id}.desktop")))
            .find(|candidate| candidate.is_file())?;
        let name = desktop_name(&file).unwrap_or_else(|| id.to_string());
        let argv = if present("gio") {
            vec![
                "gio".to_string(),
                "launch".to_string(),
                file.to_string_lossy().into_owned(),
            ]
        } else if present("gtk-launch") {
            vec!["gtk-launch".to_string(), id.to_string()]
        } else {
            return None;
        };
        Some(Self { hint: name, argv })
    }
}

/// `$XDG_DATA_HOME` then `$XDG_DATA_DIRS`, with the spec's defaults. On this
/// session the list is where flatpak exports its entries, which is how a
/// flatpak app is found at all.
fn data_dirs() -> impl Iterator<Item = PathBuf> {
    let home = xdg_var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    let dirs = xdg_var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(std::env::split_paths(&dirs).collect::<Vec<_>>())
}

/// An XDG base-directory variable. The spec is explicit that an empty value
/// means "unset", and treating `XDG_CONFIG_HOME=` as a directory would silently
/// resolve every lookup against the process's working directory.
fn xdg_var(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

/// The entry's `Name`, which is the app's own name (`Helium`, `Resources`) and
/// reads better than the binary buried in its `Exec` line. Localised
/// `Name[xx]` keys and later groups (the desktop actions) are not it.
fn desktop_name(file: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines()
        .skip_while(|line| line.trim() != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('['))
        .find_map(|line| line.strip_prefix("Name="))
        .map(|name| name.trim().to_string())
}

/// The quick-launch card: launcher first, then one entry per role that is
/// actually installed, whether as a binary or as a desktop entry.
fn entries(ctx: &Ctx) -> Vec<Entry> {
    /// nf-md-menu, waybar's `custom/trigger` glyph.
    const LAUNCHER_GLYPH: &str = "\u{f035c}";
    /// nf-md-console, nf-md-folder, nf-md-web, nf-md-chart-line.
    const TERMINAL_GLYPH: &str = "\u{f018d}";
    const FILES_GLYPH: &str = "\u{f024b}";
    const BROWSER_GLYPH: &str = "\u{f059f}";
    const MONITOR_GLYPH: &str = "\u{f012a}";

    let mut entries = Vec::with_capacity(5);
    if let Some(launcher) = ctx.launcher.as_deref().and_then(Target::command) {
        entries.push(Entry::new(LAUNCHER_GLYPH, "Applications", launcher));
    }
    if let Some(terminal) = Target::command(ctx.terminal.shell()) {
        let terminal = Target {
            hint: ctx.terminal.name().to_owned(),
            ..terminal
        };
        entries.push(Entry::new(TERMINAL_GLYPH, "Terminal", terminal));
    }
    if let Some(files) = first_target(&["nautilus", "dolphin", "thunar", "nemo", "pcmanfm"]) {
        entries.push(Entry::new(FILES_GLYPH, "Files", files));
    }
    if let Some(browser) = browser() {
        entries.push(Entry::new(BROWSER_GLYPH, "Browser", browser));
    }
    if let Some(monitor) = monitor(ctx) {
        entries.push(Entry::new(MONITOR_GLYPH, "System monitor", monitor));
    }
    entries
}

/// Resources first: it is this session's system monitor, and it is a flatpak,
/// so only its desktop entry can start it. A TUI in the terminal is the last
/// resort, which is what the waybar power menu did.
fn monitor(ctx: &Ctx) -> Option<Target> {
    Target::binary("resources")
        .or_else(|| Target::desktop("net.nokyan.Resources"))
        .or_else(|| Target::binary("missioncenter"))
        .or_else(|| Target::desktop("io.missioncenter.MissionCenter"))
        .or_else(|| Target::binary("gnome-system-monitor"))
        .or_else(|| Target::binary("plasma-systemmonitor"))
        .or_else(|| {
            let tui = first_target(&["btop", "htop"])?;
            Target::binary(ctx.terminal.program())?;
            Some(Target {
                argv: ctx.terminal.wrap([tui.argv[0].as_str()]),
                hint: tui.hint,
            })
        })
}

/// `$BROWSER` wins, so a session that points somewhere unusual (an AppImage
/// behind a desktop entry, a wrapper script) is honoured first. Failing that,
/// the browser this session actually opens links with — which is the answer the
/// user expects, and on this machine is not any of the well-known names.
fn browser() -> Option<Target> {
    let configured = std::env::var("BROWSER")
        .ok()
        .filter(|browser| !browser.is_empty())
        .and_then(|browser| {
            if browser.ends_with(".desktop") {
                Target::desktop(&browser)
            } else {
                Target::binary(&browser)
            }
        });
    configured
        .or_else(|| default_handler("x-scheme-handler/https"))
        .or_else(|| {
            first_target(&[
                "firefox",
                "chromium",
                "google-chrome-stable",
                "brave",
                "epiphany",
                "qutebrowser",
            ])
        })
}

/// The session's default application for a mime type, read from the
/// `mimeapps.list` chain the way `xdg-settings` reads it: the user's config
/// first, then the system files, `[Default Applications]` ahead of
/// `[Added Associations]`. The first id whose desktop file is installed wins,
/// because a default left behind by an uninstalled app is not an application.
fn default_handler(mime: &str) -> Option<Target> {
    let config_home = xdg_var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    let config_dirs = xdg_var("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
    let lists = config_home
        .into_iter()
        .chain(std::env::split_paths(&config_dirs).collect::<Vec<_>>())
        .map(|dir| dir.join("mimeapps.list"))
        .chain(data_dirs().map(|dir| dir.join("applications").join("mimeapps.list")));

    for list in lists {
        let Ok(text) = std::fs::read_to_string(&list) else {
            continue;
        };
        for group in ["[Default Applications]", "[Added Associations]"] {
            // Keys are exact: `x-scheme-handler/http` must not answer for
            // `x-scheme-handler/https`, so the `=` is part of the match.
            let ids = text
                .lines()
                .skip_while(|line| line.trim() != group)
                .skip(1)
                .take_while(|line| !line.trim_start().starts_with('['))
                .find_map(|line| line.strip_prefix(mime)?.strip_prefix('='));
            let Some(ids) = ids else {
                continue;
            };
            if let Some(target) = ids
                .split(';')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .find_map(Target::desktop)
            {
                return Some(target);
            }
        }
    }
    None
}

fn first_target(candidates: &[&str]) -> Option<Target> {
    candidates.iter().find_map(|program| Target::binary(program))
}

fn leaf(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// Is this program installed?
///
/// [`State::popup`] runs once per frame while the launcher popup is open, and
/// every row asks, so the answer is memoised: one `stat` per binary for the
/// life of the process, and a map lookup after that.
fn present(program: &str) -> bool {
    static CACHE: LazyLock<RwLock<HashMap<String, bool>>> =
        LazyLock::new(|| RwLock::new(HashMap::new()));

    if let Some(&found) = CACHE
        .read()
        .expect("launcher probe cache poisoned")
        .get(program)
    {
        return found;
    }
    let found = resolve(program).is_some();
    CACHE
        .write()
        .expect("launcher probe cache poisoned")
        .insert(program.to_string(), found);
    found
}

fn resolve(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let path = PathBuf::from(program);
        return path.is_file().then_some(path);
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join(program))
            .find(|candidate| candidate.is_file())
    })
}

/// Start `argv` detached: own process group, no stdio, reaped in the background
/// so the bar neither blocks on it nor leaves a zombie behind.
fn spawn_detached(argv: &[String]) -> anyhow::Result<()> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("empty command"))?;
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .kill_on_drop(false)
        .spawn()
        .map_err(|error| anyhow::anyhow!("{program}: {error}"))?;
    tokio::spawn(async move {
        let mut child = child;
        let _ = child.wait().await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_logo_table_is_sorted_for_its_binary_search() {
        assert!(LOGOS.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn the_logo_follows_id_then_id_like_then_tux() {
        assert_eq!(logo_for("NAME=\"CachyOS Linux\"\nID=cachyos\nID_LIKE=arch\n"), "\u{f385}");
        assert_eq!(logo_for("ID=\"fedora\"\n"), "\u{f30a}");
        assert_eq!(logo_for("ID='debian'\n"), "\u{f306}");
        assert_eq!(
            logo_for("ID=bazzite\nID_LIKE=\"fedora rhel\"\n"),
            "\u{f30a}",
            "an unknown derivative takes its parent's logo"
        );
        assert_eq!(logo_for("ID=pop\nVERSION_ID=\"22.04\"\n"), "\u{f32a}");
        assert_eq!(logo_for("ID=somethingnew\n"), TUX);
        assert_eq!(logo_for(""), TUX);
    }
}
