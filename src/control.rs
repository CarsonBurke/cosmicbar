//! Control socket: `cosmicbar toggle network` from a compositor keybind.
//!
//! waybar could only be poked with `pkill -SIGRTMIN+N`, which refreshes a
//! module but cannot open anything. A line-oriented unix socket lets a niri
//! bind drive the bar's popups directly.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use cosmic::iced::Subscription;
use cosmic::iced::futures::SinkExt;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

const MAX_COMMAND_BYTES: usize = 4096;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONNECTIONS: usize = 16;

use crate::bar::Message;
use crate::modules::ModuleId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Open the module's popup, or close it if that popup is already open.
    Toggle(ModuleId),
    /// Close whatever popup is open.
    Close,
    /// Re-read the config file.
    Reload,
    /// Apply the named brightness mode, or step to the next one.
    BrightnessMode(Option<String>),
}

impl Command {
    pub fn parse(line: &str) -> anyhow::Result<Self> {
        let mut words = line.split_whitespace();
        let command = match words.next() {
            Some("toggle") => {
                let name = words.next().context("toggle needs a module name")?;
                let module = ModuleId::parse_declared(name)
                    .with_context(|| format!("unknown module `{name}`"))?;
                Self::Toggle(module)
            }
            Some("close") => Self::Close,
            Some("reload") => Self::Reload,
            Some("brightness-mode") => {
                // A mode's name may have spaces in it.
                let name = words.collect::<Vec<_>>().join(" ");
                return Ok(Self::BrightnessMode((!name.is_empty()).then_some(name)));
            }
            Some(other) => anyhow::bail!("unknown command `{other}`"),
            None => anyhow::bail!("empty command"),
        };
        anyhow::ensure!(words.next().is_none(), "unexpected command argument");
        Ok(command)
    }
}

/// The bar's socket for the display this process is on: one bar per display,
/// so a nested session's binds reach the nested bar.
pub fn socket_path() -> PathBuf {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let runtime = set("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    // libwayland's own default.
    let display = set("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into());
    runtime.join(socket_name(&runtime, Path::new(&display)))
}

/// The socket's file name for `display`.
///
/// libwayland reads `WAYLAND_DISPLAY` as a socket name in the runtime dir
/// unless it is an absolute path. An absolute path into the runtime dir is the
/// same display as its bare name, so it gets the same socket, or a keybind and
/// a bar that spell it differently would never meet. Any other path has its
/// slashes escaped, as a file name cannot hold them.
fn socket_name(runtime: &Path, display: &Path) -> OsString {
    let display = display.strip_prefix(runtime).unwrap_or(display);
    let mut name = b"cosmicbar-".to_vec();
    for &byte in display.as_os_str().as_bytes() {
        match byte {
            b'%' => name.extend_from_slice(b"%25"),
            b'/' => name.extend_from_slice(b"%2F"),
            byte => name.push(byte),
        }
    }
    name.extend_from_slice(b".sock");
    OsString::from_vec(name)
}

/// Listen on `path`, taking it over from a bar that died without removing it.
///
/// Binding first and probing only when the name is taken keeps a live bar's
/// socket safe: the old order (probe whatever is there, then bind) connected
/// to a live bar on every start, which it logged as an empty command, and then
/// failed to bind with nothing but an error line, leaving the new bar deaf
/// while every keybind went to the old one.
fn bind(path: &Path) -> anyhow::Result<tokio::net::UnixListener> {
    match tokio::net::UnixListener::bind(path) {
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            anyhow::ensure!(
                std::os::unix::net::UnixStream::connect(path).is_err(),
                "another cosmicbar is already listening there; this one takes no commands"
            );
            std::fs::remove_file(path).context("removing a stale socket")?;
            Ok(tokio::net::UnixListener::bind(path)?)
        }
        bound => Ok(bound?),
    }
}

/// Send one command to a running bar.
pub fn send(line: &str) -> anyhow::Result<()> {
    Command::parse(line)?;
    anyhow::ensure!(line.len() < MAX_COMMAND_BYTES, "command is too long");
    anyhow::ensure!(!line.contains(['\n', '\r']), "command must be one line");
    let path = socket_path();
    let mut stream = std::os::unix::net::UnixStream::connect(&path)
        .with_context(|| format!("no bar listening on {}", path.display()))?;
    stream.set_write_timeout(Some(COMMAND_TIMEOUT))?;
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}

/// The command a client sent, or `None` for a connection closed without a
/// byte: another bar starting on this display checks the socket is live that
/// way, and that is not an error.
async fn read_command(stream: tokio::net::UnixStream) -> anyhow::Result<Option<Command>> {
    let mut reader = BufReader::new(stream.take(MAX_COMMAND_BYTES as u64));
    let mut line = Vec::new();
    tokio::time::timeout(COMMAND_TIMEOUT, reader.read_until(b'\n', &mut line))
        .await
        .context("control command timed out")??;
    if line.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(
        line.len() < MAX_COMMAND_BYTES || line.ends_with(b"\n"),
        "command is too long"
    );
    Command::parse(std::str::from_utf8(&line)?.trim()).map(Some)
}

async fn serve(
    listener: tokio::net::UnixListener,
    sender: cosmic::iced::futures::channel::mpsc::Sender<Message>,
) {
    // Read connections independently: a client waiting to write must neither
    // lose its command nor hold every keybind behind it. A JoinSet bounds and
    // cancels the outstanding readers when this subscription is dropped.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        log::error!("accepting control connection: {error}");
                        return;
                    }
                };
                let mut sender = sender.clone();
                connections.spawn(async move {
                    match read_command(stream).await {
                        Ok(Some(command)) => { let _ = sender.send(Message::Control(command)).await; }
                        Ok(None) => log::debug!("control socket: connection closed without a command"),
                        Err(error) => log::warn!("control socket: {error:#}"),
                    }
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// Accept control connections for as long as the bar runs.
pub fn subscription() -> Subscription<Message> {
    Subscription::run(|| {
        cosmic::iced::stream::channel(4, async move |sender| {
            let path = socket_path();
            let listener = match bind(&path) {
                Ok(listener) => listener,
                Err(error) => {
                    log::error!("control socket {}: {error:#}", path.display());
                    return;
                }
            };
            log::info!("control socket at {}", path.display());
            serve(listener, sender).await;
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn rejects_invalid_cli_commands_and_extra_arguments() {
        for line in [
            "",
            "wat",
            "toggle",
            "toggle missing",
            "toggle network extra",
            "close extra",
            "reload extra",
        ] {
            assert!(Command::parse(line).is_err(), "{line}");
        }
        assert_eq!(
            Command::parse("brightness-mode late evening").unwrap(),
            Command::BrightnessMode(Some("late evening".into()))
        );
    }

    #[tokio::test]
    async fn reads_commands_written_after_accept_and_in_fragments() {
        let (reader, mut writer) = tokio::net::UnixStream::pair().unwrap();
        let received = tokio::spawn(read_command(reader));
        tokio::task::yield_now().await;
        assert!(!received.is_finished());
        writer.write_all(b"toggle net").await.unwrap();
        tokio::task::yield_now().await;
        assert!(!received.is_finished());
        writer.write_all(b"work").await.unwrap();
        tokio::task::yield_now().await;
        writer.write_all(b"\n").await.unwrap();
        assert_eq!(
            received.await.unwrap().unwrap(),
            Some(Command::Toggle(ModuleId::Network))
        );
    }

    #[tokio::test]
    async fn a_connection_closed_without_a_byte_is_no_command() {
        let (reader, writer) = tokio::net::UnixStream::pair().unwrap();
        drop(writer);
        assert_eq!(read_command(reader).await.unwrap(), None);
    }

    #[test]
    fn an_absolute_display_names_the_same_socket_as_its_bare_name() {
        let runtime = Path::new("/run/user/1000");
        let name = |display: &str| socket_name(runtime, Path::new(display));
        assert_eq!(name("wayland-1"), "cosmicbar-wayland-1.sock");
        assert_eq!(name("/run/user/1000/wayland-1"), "cosmicbar-wayland-1.sock");
        // Elsewhere, still one file name, and not one a bare name can collide
        // with.
        assert_eq!(name("/tmp/w%1"), "cosmicbar-%2Ftmp%2Fw%251.sock");
        assert_eq!(
            name("/run/user/10000/w"),
            "cosmicbar-%2Frun%2Fuser%2F10000%2Fw.sock"
        );
    }

    /// Leave a stream socket file at `path` that refuses connections.
    ///
    /// Bound but never listening, rather than a listener that is dropped:
    /// other tests spawn processes concurrently, and a child forked while a
    /// listener is open holds its descriptor until it execs, so for that
    /// window the "dead" socket still accepts connections and the take-over
    /// sees a live bar. A socket that never listened refuses whoever holds it.
    fn dead_socket(path: &Path) {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: plain syscalls on a descriptor owned here and closed by
        // `OwnedFd`; `addr` is a zeroed `sockaddr_un` with a path that fits.
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
            let fd = OwnedFd::from_raw_fd(fd);
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let bytes = path.as_os_str().as_bytes();
            assert!(bytes.len() < addr.sun_path.len(), "socket path too long");
            for (slot, &byte) in addr.sun_path.iter_mut().zip(bytes) {
                *slot = byte as libc::c_char;
            }
            let bound = libc::bind(
                std::os::fd::AsRawFd::as_raw_fd(&fd),
                (&raw const addr).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            );
            assert_eq!(bound, 0, "bind: {}", std::io::Error::last_os_error());
        }
    }

    #[tokio::test]
    async fn binding_replaces_a_dead_socket_and_leaves_a_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        // A socket file nobody listens on, as a bar that was killed leaves.
        dead_socket(&path);
        assert!(path.exists());
        let live = bind(&path).expect("a stale socket is taken over");
        // A second bar on the same display neither steals it nor removes it.
        let error = bind(&path).unwrap_err().to_string();
        assert!(error.contains("already listening"), "{error}");
        let (stream, _) = live.accept().await.unwrap();
        assert_eq!(read_command(stream).await.unwrap(), None, "the probe");
        drop(live);
    }

    #[tokio::test]
    async fn rejects_oversized_commands_before_newline() {
        let (reader, mut writer) = tokio::net::UnixStream::pair().unwrap();
        let received = tokio::spawn(read_command(reader));
        writer
            .write_all(&vec![b'a'; MAX_COMMAND_BYTES])
            .await
            .unwrap();
        assert!(
            received
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("too long")
        );
    }

    #[tokio::test]
    async fn waiting_client_does_not_block_another_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (sender, mut messages) = cosmic::iced::futures::channel::mpsc::channel(4);
        let server = tokio::spawn(serve(listener, sender));
        let _waiting = tokio::net::UnixStream::connect(&path).await.unwrap();
        let mut writer = tokio::net::UnixStream::connect(&path).await.unwrap();
        writer.write_all(b"close\n").await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), messages.next())
                .await
                .unwrap(),
            Some(Message::Control(Command::Close))
        ));
        server.abort();
        let _ = server.await;
    }
}
