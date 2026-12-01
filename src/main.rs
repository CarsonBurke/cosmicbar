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

/// Worker threads for the async runtime that drives every subscription and
/// task. The bar's async work is waiting on sockets and timers; anything slow
/// runs in `spawn_blocking`. One worker is plenty, and a pool of them hands
/// every wakeup from one parked thread to another.
const WORKER_THREADS: &str = "1";
const WORKER_THREADS_VAR: &str = "TOKIO_WORKER_THREADS";

fn main() -> cosmic::iced::Result {
    // libcosmic starts iced with iced's default executor and never reads
    // `Application::Executor`, so the single-worker executor the bar names is
    // ignored and tokio starts a worker per core (32 threads on a 16-core
    // desktop). That runtime sizes itself from this variable. It stays set for
    // the life of the process, since changing the environment once threads
    // exist is a data race with any of them reading it, and `command` keeps it
    // from every child. A value the user set is theirs, children included.
    if std::env::var_os(WORKER_THREADS_VAR).is_none() {
        // SAFETY: nothing else runs yet: no thread has been spawned, so no one
        // can be reading the environment concurrently.
        unsafe { std::env::set_var(WORKER_THREADS_VAR, WORKER_THREADS) };
        PINNED_WORKERS.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,cosmicbar=info"),
    )
    .init();

    // `cosmicbar toggle network` talks to the running bar instead of starting one.
    let args: Vec<String> = std::env::args().skip(1).collect();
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

/// Whether `main` set the worker count, and so has to keep it from children.
static PINNED_WORKERS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A command for any program the bar starts: helpers, extensions, terminals
/// and the user's own launches. The bar's worker count is the bar's alone;
/// without this, every program started from it (and everything those start)
/// would run its own tokio runtime on one worker too.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    if PINNED_WORKERS.load(std::sync::atomic::Ordering::Relaxed) {
        command.env_remove(WORKER_THREADS_VAR);
    }
    command
}
