//! cosmicbar — a libcosmic (wlr-layer-shell) status bar.
//!
//! One process owns one layer surface per output; every module is a Rust
//! widget fed by a push subscription (unix socket, D-Bus signal, niri IPC
//! event stream) instead of a polling shell script.

mod bar;
mod config;
mod confirm;
mod control;
mod extension;
mod fill;
mod focus;
mod glyph;
mod hairline;
mod history;
mod hover;
mod modules;
mod overflow;
mod persist;
mod plot;
mod popup;
mod pressure;
mod progress;
mod regions;
mod reserve;
mod session;
mod slider;
mod theme;
mod toggle;
mod tracked;

const USAGE: &str = "\
Usage: cosmicbar [COMMAND]

With no command, start the bar. A command is sent to the bar already running
on this Wayland display.

Commands:
  toggle <module>          open or close a module's popup
                           (a module, group:<name> or extension:<name>)
  close                    close the open popup
  reload                   re-read the config and brightness modes
  brightness-mode [name]   apply a brightness mode, or step to the next one

Options:
  -h, --help               print this help
  -V, --version            print the version

Config: $XDG_CONFIG_HOME/cosmicbar/config.toml
";

fn main() -> cosmic::iced::Result {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,cosmicbar=info"),
    )
    .init();

    // `cosmicbar toggle network` talks to the running bar instead of starting one.
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Answered before the config is read: neither depends on it, and a
    // packaging script asking for the version should not log a config error.
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("cosmicbar {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            print!("{USAGE}");
            return Ok(());
        }
        _ => {}
    }
    // Loading placements also registers extension names for command validation.
    let config = config::Config::load();
    if !args.is_empty() {
        let line = args.join(" ");
        if let Err(error) = control::send(&line) {
            eprintln!("cosmicbar: {error:#}");
            std::process::exit(1);
        }
        return Ok(());
    }

    theme::set_font(theme::font(config.font_weight_bold));
    theme::set_icon_font(theme::icon_font(config.font_weight_bold));

    let settings = cosmic::app::Settings::default()
        // The bar owns layer surfaces only: no xdg-toplevel, and closing a
        // surface (output unplugged) must not end the process.
        .no_main_window(true)
        .exit_on_close(false)
        .antialiasing(true)
        .client_decorations(false)
        .default_text_size(config.font_size)
        .default_font(theme::font(config.font_weight_bold))
        // Use the live COSMIC preference so default widgets and the bar's own
        // palette agree, including after a light/dark or accent change.
        .theme(cosmic::theme::system_preference());

    cosmic::app::run::<bar::Bar>(settings, config)
}
