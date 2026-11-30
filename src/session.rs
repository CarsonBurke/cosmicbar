//! The bar lives exactly as long as its Wayland connection, and its helper
//! processes live no longer than the bar.
//!
//! iced's Wayland backend does not end the process reliably when the
//! compositor goes away. Its SCTK thread logs the dispatch error and retries in
//! a hot loop, sending the main loop a wakeup on every pass. With only bar
//! surfaces, each wakeup costs next to nothing, so the main loop drains them,
//! winit's own flush check sees the dead connection and the bar exits. An open
//! popup is a surface iced never considers idle. Each wakeup then runs a full UI
//! pass, the wakeups arrive faster than they are handled, and winit never gets
//! back to that check: three cores spin and the log floods until someone kills
//! the bar. Nothing in this module costs anything until that moment.
//!
//! The watcher here covers the compositor closing the socket. A connection
//! libwayland declares dead on its own side, with the socket still open, would
//! spin the same way; only a fix in iced's loop covers that.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cosmic::cctk::sctk::reexports::client::Proxy;
use cosmic::cctk::sctk::reexports::client::backend::{WaylandError, WeakBackend};
use cosmic::cctk::sctk::reexports::client::protocol::wl_output::WlOutput;

/// Exit status when the compositor connection is lost: the same failure winit
/// reports on that path when it gets to see it, so a service manager's restart
/// policy treats both alike.
const LOST_DISPLAY_STATUS: i32 = 1;

/// How long a hangup waits for libwayland to name the error. A compositor that
/// drops a client for a protocol error sends the error and then closes, so the
/// hangup can arrive before the SCTK thread has read the error event; it
/// usually has within a millisecond. The SCTK thread spins and logs meanwhile,
/// so the wait ends the moment the error is known.
const ERROR_GRACE: Duration = Duration::from_millis(100);
const ERROR_CHECK: Duration = Duration::from_millis(1);

/// The watcher only formats one log line; the default 2 MiB would be waste.
const WATCHER_STACK: usize = 64 << 10;

/// Exit as soon as the Wayland connection that `output` belongs to hangs up.
///
/// Any proxy leads to the connection, and an output is the first one the bar
/// is handed; once a watcher runs, later calls are no-ops. It is one thread
/// blocked in `poll(2)` on a duplicate of the display socket with no events
/// requested, so it never wakes for ordinary traffic and never reads the socket
/// out from under libwayland. Only `POLLHUP`/`POLLERR` end the wait, and the
/// kernel raises those when the compositor closes the connection, whether it
/// quit, crashed or dropped this client over a protocol error.
pub fn exit_with_display(output: &WlOutput) {
    static ARMED: AtomicBool = AtomicBool::new(false);
    if ARMED.swap(true, Ordering::Relaxed) {
        return;
    }
    if let Err(error) = spawn_watcher(output) {
        // The next output gets another try.
        ARMED.store(false, Ordering::Relaxed);
        log::warn!("not watching the Wayland connection: {error}");
    }
}

fn spawn_watcher(output: &WlOutput) -> io::Result<()> {
    let backend = output
        .backend()
        .upgrade()
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))?;
    // A duplicate, so the socket can't close or be renumbered under poll.
    let socket = backend.poll_fd().try_clone_to_owned()?;
    // Weak: the watcher must not keep the connection's state alive by itself.
    let backend = backend.downgrade();
    std::thread::Builder::new()
        .name("display-watch".into())
        .stack_size(WATCHER_STACK)
        .spawn(move || watch(&socket, &backend))?;
    Ok(())
}

fn watch(socket: &OwnedFd, backend: &WeakBackend) {
    let mut entry = libc::pollfd {
        fd: socket.as_raw_fd(),
        // Hangup and error are always reported; asking for nothing else keeps
        // this thread asleep through every message the compositor sends.
        events: 0,
        revents: 0,
    };
    loop {
        // SAFETY: one valid `pollfd` that outlives the call.
        if unsafe { libc::poll(&mut entry, 1, -1) } >= 0 {
            if entry.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                break;
            }
            if entry.revents & libc::POLLNVAL != 0 {
                // Only possible if something closed a descriptor it didn't
                // own; that is a bug elsewhere, not a lost compositor.
                log::warn!("stopped watching the Wayland connection: descriptor closed");
                return;
            }
            continue;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            log::warn!("stopped watching the Wayland connection: {error}");
            return;
        }
    }
    match connection_error(backend) {
        Some(WaylandError::Protocol(error)) => {
            log::error!("Wayland protocol error, compositor dropped the bar: {error}; exiting");
        }
        Some(error) => log::error!("Wayland connection lost: {error}; exiting"),
        None => log::error!("Wayland connection lost; exiting"),
    }
    // `_exit`, not `exit`: the main thread may be mid-frame, and `exit` would
    // run C atexit handlers (graphics drivers among them) underneath it. There
    // is nothing to flush (stderr is unbuffered, stdout unused) and nothing to
    // tear down on a compositor that is gone; helper processes follow through
    // `die_with_bar`.
    // SAFETY: `_exit` is async-signal-safe and takes no locks.
    unsafe { libc::_exit(LOST_DISPLAY_STATUS) }
}

/// The error libwayland recorded for the connection, waiting up to
/// [`ERROR_GRACE`] for the SCTK thread to read it off the dead socket.
fn connection_error(backend: &WeakBackend) -> Option<WaylandError> {
    let deadline = Instant::now() + ERROR_GRACE;
    loop {
        let error = backend.upgrade().and_then(|backend| backend.last_error());
        if error.is_some() || Instant::now() >= deadline {
            return error;
        }
        std::thread::sleep(ERROR_CHECK);
    }
}

/// Make a helper the bar owns receive `SIGTERM` when the bar dies, however it
/// dies.
///
/// `kill_on_drop` only covers an orderly shutdown that drops the `Child`. A
/// bar that is killed, aborts on a panic, or exits without unwinding runs no
/// destructors, and a helper waiting on anything but its stdin would be
/// orphaned.
///
/// The kernel sends the signal when the *thread* that spawned the child exits,
/// so spawn only from async code on the runtime's worker thread
/// (`cosmic::executor::Default` runs one, for the bar's lifetime). A
/// `spawn_blocking` thread exits after idling and would take the helper with
/// it, and `block_in_place` hands the current worker's role to a new thread, so
/// the old one can retire later in the same way.
pub fn die_with_bar(command: &mut tokio::process::Command) -> &mut tokio::process::Command {
    // SAFETY: `getpid` is async-signal-safe; this runs before the fork.
    let bar = unsafe { libc::getpid() };
    // SAFETY: the hook only makes async-signal-safe calls (`prctl`, `getppid`)
    // and allocates nothing.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(io::Error::last_os_error());
            }
            // The bar died between fork and prctl, so the signal will never
            // come: don't start a helper nobody owns.
            if libc::getppid() != bar {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// The kernel ties the signal to the spawning thread, so a thread that
    /// spawns a helper and exits stands in for the bar dying.
    #[test]
    fn helper_is_terminated_when_its_spawner_dies() {
        let pid = std::thread::spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut command = tokio::process::Command::new("sleep");
                    command.arg("60").stdin(Stdio::null());
                    let child = die_with_bar(&mut command).spawn().unwrap();
                    let pid = child.id().unwrap() as libc::pid_t;
                    // Not dropped: the test reaps it, not tokio.
                    std::mem::forget(child);
                    pid
                })
        })
        .join()
        .unwrap();

        let mut status = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: waiting on this process's own child; `status` is a valid out-param.
        while unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } != pid {
            assert!(Instant::now() < deadline, "helper outlived its spawner");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGTERM);
    }
}
