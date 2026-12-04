//! The programs the bar hands work to: a terminal for the TUI buttons
//! (`nmtui`, `bluetoothctl`, the upgrade, a system monitor) and the session
//! launcher. Each can be set in the config; left unset, it is whichever known
//! one is installed, so a fresh config works on a machine that is not this one.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;

/// A command line as the config writes it: one program, or a program and its
/// arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum CommandLine {
    Program(String),
    Argv(Vec<String>),
}

/// A terminal, as the prefix that runs a program in a new window of it:
/// `kitty -e`, `wezterm start --always-new-process --`, `foot`. Cheap to
/// clone, since every frame's `Ctx` carries one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    prefix: Arc<[String]>,
    /// How much of `prefix` opens a shell on its own: all but the trailing
    /// separator, so `["uwsm", "app", "--", "foot"]` stays whole and
    /// `["ptyxis", "--"]` is `ptyxis`.
    shell: usize,
}

/// Terminals tried, in order, when neither the config nor `$TERMINAL` names
/// one, each with what goes between its name and the program it should run.
/// `xdg-terminal-exec` comes first: it is the session's own choice where it is
/// installed. A terminal named in the config is looked up here too, so
/// `terminal = "wezterm"` gets its arguments without spelling them out.
///
/// The upgrade waits for the terminal to exit to know it is over, so a
/// terminal that hands its window to a running server is asked not to:
/// `--wait`, `--disable-server`, `--always-new-process`, `-u` (no D-Bus).
/// Tilix is left out: its `-e` takes the command as one string.
const TERMINALS: &[(&str, &[&str])] = &[
    ("xdg-terminal-exec", &[]),
    ("kitty", &["-e"]),
    ("foot", &[]),
    ("alacritty", &["-e"]),
    ("ghostty", &["-e"]),
    ("wezterm", &["start", "--always-new-process", "--"]),
    ("gnome-terminal", &["--wait", "--"]),
    ("konsole", &["-e"]),
    ("xfce4-terminal", &["--disable-server", "-x"]),
    ("terminator", &["-u", "-x"]),
    ("x-terminal-emulator", &["-e"]),
    ("xterm", &["-e"]),
];

/// What ends a terminal's prefix and starts the program it runs.
const SEPARATORS: &[&str] = &["-e", "-x", "--", "--command", "--execute"];

impl Terminal {
    /// The terminal the config asks for, or the one this session has.
    pub fn resolve(asked: Option<&CommandLine>) -> Self {
        match asked {
            Some(CommandLine::Program(program)) => Self::named(program, &[]),
            Some(CommandLine::Argv(argv)) => Self::listed(argv),
            None => Self::detect(),
        }
    }

    /// `$TERMINAL` when it names an installed program, else the first known
    /// terminal installed. With none, `xterm`: launching it fails, and the
    /// button that tried says so.
    fn detect() -> Self {
        Self::from_env(std::env::var("TERMINAL").ok().as_deref())
            .or_else(|| {
                TERMINALS
                    .iter()
                    .find(|(program, _)| installed(program))
                    .map(|(program, _)| Self::named(program, &[]))
            })
            .unwrap_or_else(|| Self::named("xterm", &[]))
    }

    /// `$TERMINAL`, which some set with options of their own
    /// (`kitty --single-instance`); those go before the separator.
    fn from_env(variable: Option<&str>) -> Option<Self> {
        let mut words = variable?.split_whitespace();
        let program = words.next().filter(|program| installed(program))?;
        Some(Self::named(program, &words.collect::<Vec<_>>()))
    }

    /// A terminal by name or path, with its known separator; `-e`, which most
    /// terminals take, for one this table does not know.
    fn named(program: &str, options: &[&str]) -> Self {
        let separator = TERMINALS
            .iter()
            .find(|(known, _)| *known == leaf(program))
            .map_or(&["-e"][..], |(_, separator)| separator);
        let prefix: Arc<[String]> = std::iter::once(program)
            .chain(options.iter().copied())
            .chain(separator.iter().copied())
            .map(str::to_owned)
            .collect();
        Self {
            shell: 1 + options.len(),
            prefix,
        }
    }

    /// A prefix written out in the config.
    fn listed(argv: &[String]) -> Self {
        let separators = argv
            .iter()
            .rev()
            .take_while(|arg| SEPARATORS.contains(&arg.as_str()))
            .count();
        Self {
            // `Config::parse` refuses an empty list; a list of only
            // separators still keeps its first word to run.
            shell: (argv.len() - separators).max(1),
            prefix: argv.into(),
        }
    }

    /// The program the prefix starts with.
    pub fn program(&self) -> &str {
        &self.prefix[0]
    }

    /// The command line that opens the terminal with a shell.
    pub fn shell(&self) -> &[String] {
        &self.prefix[..self.shell]
    }

    /// What to call the terminal: the first word of [`Terminal::shell`] that
    /// names a terminal this module knows, which sees past a wrapper such as
    /// `uwsm app --`; else the program.
    pub fn name(&self) -> &str {
        self.shell()
            .iter()
            .map(|arg| leaf(arg))
            .find(|word| TERMINALS.iter().any(|(known, _)| known == word))
            .unwrap_or_else(|| leaf(self.program()))
    }

    /// The command line that runs `command` in a new window.
    pub fn wrap<'a>(&self, command: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        self.prefix
            .iter()
            .cloned()
            .chain(command.into_iter().map(str::to_owned))
            .collect()
    }

    /// Run `program` in a new window and wait for the window to close.
    pub async fn run(&self, program: &str) -> anyhow::Result<()> {
        use anyhow::Context;
        let status = self
            .command([program])
            .status()
            .await
            .with_context(|| format!("starting {self} {program}"))?;
        anyhow::ensure!(status.success(), "{self} {program}: {status}");
        Ok(())
    }

    /// [`Terminal::wrap`] as a process to start.
    pub fn command<'a>(
        &self,
        command: impl IntoIterator<Item = &'a str>,
    ) -> tokio::process::Command {
        let mut process = tokio::process::Command::new(self.program());
        process.args(&self.prefix[1..]).args(command);
        process
    }
}

impl std::fmt::Display for Terminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.prefix.join(" "))
    }
}

/// Launchers tried, in order, when the config names none.
const LAUNCHERS: &[&[&str]] = &[
    &["walker"],
    &["fuzzel"],
    &["anyrun"],
    &["rofi", "-show", "drun"],
    &["wofi", "--show", "drun"],
    &["tofi-drun", "--drun-launch=true"],
];

/// The application launcher the launcher card opens first: the config's, or
/// the first known one installed. `None` leaves the entry out, as does
/// `launcher = []`.
pub fn launcher(asked: Option<&CommandLine>) -> Option<Arc<[String]>> {
    match asked {
        Some(CommandLine::Program(program)) => Some([program.clone()].into()),
        Some(CommandLine::Argv(argv)) => (!argv.is_empty()).then(|| argv.as_slice().into()),
        None => LAUNCHERS
            .iter()
            .find(|argv| installed(argv[0]))
            .map(|argv| argv.iter().map(|arg| (*arg).to_owned()).collect()),
    }
}

/// Whether `program` is a file on `PATH`, or at the path it gives.
pub fn installed(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|directory| directory.join(program).is_file())
    })
}

fn leaf(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// The command that starts the app behind a desktop entry file. Its `Exec`
/// line is not the bar's to reimplement: `gio launch` (glib) and `gtk-launch`
/// (gtk) already handle field codes, `TryExec`, `Terminal=true` and startup
/// notification. `None` with neither installed.
pub fn launch_entry(entry: &Path) -> Option<Vec<std::ffi::OsString>> {
    if installed("gio") {
        return Some(vec!["gio".into(), "launch".into(), entry.into()]);
    }
    let id = entry.file_stem()?;
    installed("gtk-launch").then(|| vec!["gtk-launch".into(), id.to_owned()])
}

/// Start `argv` detached: own process group, no stdio, reaped in the background
/// so the bar neither blocks on it nor leaves a zombie behind. Must run on the
/// executor's runtime, which `tokio::process` needs.
pub fn spawn_detached(argv: &[impl AsRef<std::ffi::OsStr>]) -> anyhow::Result<()> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("empty command"))?;
    let program = program.as_ref();
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .kill_on_drop(false)
        .spawn()
        .map_err(|error| anyhow::anyhow!("{}: {error}", program.to_string_lossy()))?;
    tokio::spawn(async move {
        let mut child = child;
        let _ = child.wait().await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(terminal: &Terminal) -> Vec<&str> {
        terminal.prefix.iter().map(String::as_str).collect()
    }

    fn listed(argv: &[&str]) -> Terminal {
        Terminal::resolve(Some(&CommandLine::Argv(
            argv.iter().map(|arg| (*arg).to_owned()).collect(),
        )))
    }

    #[test]
    fn a_named_terminal_gets_its_own_separator() {
        let named = |name: &str| Terminal::resolve(Some(&CommandLine::Program(name.into())));
        assert_eq!(argv(&named("kitty")), ["kitty", "-e"]);
        assert_eq!(
            argv(&named("/usr/bin/wezterm")),
            ["/usr/bin/wezterm", "start", "--always-new-process", "--"]
        );
        assert_eq!(argv(&named("foot")), ["foot"]);
        assert_eq!(argv(&named("xdg-terminal-exec")), ["xdg-terminal-exec"]);
        assert_eq!(
            argv(&named("st")),
            ["st", "-e"],
            "unknown terminals take -e"
        );
        assert_eq!(named("wezterm").shell(), ["wezterm"]);
    }

    #[test]
    fn a_listed_terminal_is_taken_as_written() {
        let terminal = listed(&["ptyxis", "--"]);
        assert_eq!(terminal.program(), "ptyxis");
        assert_eq!(terminal.wrap(["htop"]), ["ptyxis", "--", "htop"]);
        assert_eq!(terminal.to_string(), "ptyxis --");
        assert_eq!(terminal.shell(), ["ptyxis"]);
    }

    #[test]
    fn a_wrapped_terminal_opens_bare_through_its_wrapper() {
        let terminal = listed(&["uwsm", "app", "--", "foot"]);
        assert_eq!(terminal.shell(), ["uwsm", "app", "--", "foot"]);
        assert_eq!(terminal.name(), "foot");
        let terminal = listed(&["uwsm", "app", "--", "kitty", "-e"]);
        assert_eq!(terminal.shell(), ["uwsm", "app", "--", "kitty"]);
        assert_eq!(terminal.name(), "kitty");
        assert_eq!(
            listed(&["flatpak", "run", "org.gnome.Ptyxis", "--"]).name(),
            "flatpak"
        );
    }

    #[test]
    fn terminal_options_from_the_environment_go_before_the_separator() {
        // Any installed program will do: `from_env` only checks it exists.
        let program = "/bin/sh";
        let terminal = Terminal::from_env(Some(&format!("{program} --single-instance"))).unwrap();
        assert_eq!(
            terminal.wrap(["htop"]),
            [program, "--single-instance", "-e", "htop"]
        );
        assert_eq!(terminal.shell(), [program, "--single-instance"]);
        assert!(Terminal::from_env(Some("")).is_none());
        assert!(Terminal::from_env(Some("/nonexistent/terminal")).is_none());
    }

    #[test]
    fn an_empty_launcher_list_turns_the_entry_off() {
        assert_eq!(launcher(Some(&CommandLine::Argv(Vec::new()))), None);
        assert_eq!(
            launcher(Some(&CommandLine::Program("fuzzel".into()))).as_deref(),
            Some(&["fuzzel".to_owned()][..])
        );
    }
}
